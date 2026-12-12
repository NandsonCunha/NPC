//! NPC — cliente desktop.
//!
//! Módulos:
//! - `npc_client::net`  conexões com os hosts (Tokio, fora da thread da interface)
//! - `npc_client::data` o que o app sabe de cada servidor
//! - `ui_models`        estado → modelos da interface
//! - `demo`             servidores fictícios para `NPC_DEMO` / `NPC_SNAPSHOT`
//! - `profile`          perfil local salvo em disco
//! - `snapshot`         renderiza a interface fora da tela (dev)
//! - `util`             cores, horários, iniciais

// No Windows, não abrir a janela preta do terminal junto com o app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use npc_client::data::{
    AppData, ConnStatus, ServerConn, VoicePrefs, delete_cache, delete_host_dir, load_servers, new_host_dir,
    save_servers,
};
use npc_client::hotkey;
use npc_client::net::{Emit, Net, NetEvent};
use npc_client::voice::VoiceEngine;
use npc_common::identity::{check_username, password_problems};
use npc_common::protocol::{ChannelKind, ClientMsg, Message, ServerMsg};
use npc_common::{Identity, Invite};
use slint::{Color, ComponentHandle, Model, SharedString, Timer, TimerMode};

slint::include_modules!();

mod demo;
mod profile;
mod settings;
mod share;
mod snapshot;
mod ui_models;
mod util;

use profile::{Profile, color_hex, load_profile, save_profile};
use ui_models::{Me, model, refresh, voice_participants};
use util::{ME_COLOR, capitalize, color_for, initials, rgb};

/// Tudo o que o app guarda enquanto roda (só na thread da interface).
struct Ctx {
    data: AppData,
    demo: bool,
    net: Option<Net>,
    identity: Arc<Mutex<Option<Identity>>>,
    /// Eventos que a rede mandou e a interface ainda não aplicou.
    events: Arc<Mutex<Vec<(u64, NetEvent)>>>,
    emit: Option<Emit>,
    my_name: String,
    my_color: Color,
    /// Minha foto de perfil (identificador), deste PC.
    my_avatar: Option<[u8; 8]>,
    my_status: String,
    rng: u32,
    /// Hosts rodando dentro deste app, por id local do servidor.
    hosts: HashMap<u64, npc_host::Running>,
    /// Último convite gerado: (id do servidor, código).
    invite_code: Option<(u64, String)>,
    /// Endereços possíveis para o convite aberto: (rótulo, ip).
    invite_routes: Vec<(&'static str, String)>,
    /// Microfone e alto-falante abertos (só enquanto estou numa call).
    voice: Option<VoiceEngine>,
    /// Volume de cada pessoa na call, só para mim.
    voice_prefs: VoicePrefs,
    /// Microfone aberto só para o teste (fora da call).
    mic_test: Option<VoiceEngine>,
    /// Compartilhando a minha tela / assistindo a de alguém.
    sharer: Option<npc_client::screen::Sharer>,
    share_announced: bool,
    viewer: Option<npc_client::screen::Viewer>,
    /// Imagem escolhida para a próxima mensagem (já comprimida).
    attachment: Option<npc_client::images::Prepared>,
    /// Imagem aberta grande (identificador).
    viewing_image: Option<[u8; 8]>,
}

impl Ctx {
    fn me(&self) -> Me<'_> {
        Me { name: &self.my_name, color: self.my_color, status: &self.my_status, avatar: self.my_avatar }
    }

    fn username(&self) -> Option<String> {
        self.identity.lock().unwrap().as_ref().map(|i| i.username().to_string())
    }

    fn save_list(&self) {
        if self.demo {
            return;
        }
        if let Some(u) = self.username()
            && let Err(e) = save_servers(&u, &self.data)
        {
            npc_client::errlog::report(format!("Não consegui salvar a lista de servidores: {e:#}"));
        }
    }

    /// Liga (ou religa) a conexão de um servidor.
    /// Sai da call: avisa o host, fecha microfone/alto-falante e limpa a tela da call.
    fn stop_voice(&mut self, ui: &AppWindow) {
        let app = ui.global::<AppState>();
        // Sair da call encerra a tela compartilhada e a que eu assistia
        share::stop_share(self, &app);
        share::stop_watching(self, &app);
        let vs = app.get_voice_server();
        if let Some(s) = (vs >= 0).then(|| self.data.servers.get_mut(vs as usize)).flatten() {
            if !self.demo {
                s.send(ClientMsg::LeaveVoice);
            }
            if let Some(l) = &s.voice_link {
                *l.sink.lock().unwrap() = None;
            }
        }
        self.voice = None;
        app.set_call_minimized(false);
        app.set_force_muted(false);
        app.set_voice_server(-1);
        app.set_voice_channel(-1);
        app.set_sharing(false);
        app.set_participants(model(vec![]));
    }

    /// Servidor da call atual (índice).
    fn voice_server_index(&self, app: &AppState) -> Option<usize> {
        let vs = app.get_voice_server();
        (vs >= 0 && (vs as usize) < self.data.servers.len()).then_some(vs as usize)
    }

    fn voice_server(&self, ui: &AppWindow) -> Option<usize> {
        let vs = ui.global::<AppState>().get_voice_server();
        (vs >= 0 && (vs as usize) < self.data.servers.len()).then_some(vs as usize)
    }

    /// Chave pública (hex) de alguém do servidor da call.
    fn voice_peer_key(&self, ui: &AppWindow, user_id: i64) -> Option<String> {
        let s = &self.data.servers[self.voice_server(ui)?];
        s.member(user_id).map(|u| u.public_key.to_hex())
    }

    fn save_voice_prefs(&self) {
        if let Some(u) = self.username()
            && let Err(e) = self.voice_prefs.save(&u)
        {
            npc_client::errlog::report(format!("Não consegui salvar os volumes: {e:#}"));
        }
    }

    /// Manda para o host (e para o motor de áudio) o meu mudo/ensurdecido.
    fn send_voice_flags(&mut self, ui: &AppWindow) {
        let app = ui.global::<AppState>();
        let (muted, deafened) = (app.get_muted(), app.get_deafened());
        // Fica salvo: a próxima call (e o próximo login) começa igual
        if (self.voice_prefs.self_muted, self.voice_prefs.self_deafened) != (muted, deafened) {
            self.voice_prefs.self_muted = muted;
            self.voice_prefs.self_deafened = deafened;
            self.save_voice_prefs();
        }
        if let Some(v) = &self.voice {
            v.set_muted(muted);
            v.set_deafened(deafened);
        }
        let vs = app.get_voice_server();
        if !self.demo
            && let Some(s) = (vs >= 0).then(|| self.data.servers.get_mut(vs as usize)).flatten()
        {
            s.send(ClientMsg::VoiceFlags { muted, deafened });
        }
    }

    fn connect(&mut self, idx: usize, first_join: bool) {
        let (Some(net), Some(emit)) = (&self.net, &self.emit) else { return };
        let Some(identity) = self.identity.lock().unwrap().clone() else { return };
        let s = &mut self.data.servers[idx];
        let (tx, link) =
            net.connect_with_voice(s.id, s.invite.clone(), identity, self.my_name.clone(), first_join, emit.clone());
        s.tx = Some(tx);
        s.voice_link = Some(link);
        s.status = ConnStatus::Connecting;
    }

    /// Carrega a lista salva desta conta, liga os hosts deste PC e conecta em todos.
    fn connect_saved(&mut self) -> Vec<String> {
        let mut warnings = vec![];
        let Some(user) = self.username() else { return warnings };
        self.voice_prefs = VoicePrefs::load(&user);
        let mut port_changed = false;
        for saved in load_servers(&user) {
            let Ok(mut invite) = Invite::parse(&saved.invite) else { continue };
            if self.data.find_by_fingerprint(&invite.fingerprint).is_some() {
                continue;
            }
            let id = self.data.new_id();
            if let Some(dir) = &saved.host_dir {
                match self.start_host(id, dir, invite.port) {
                    Ok(port) if port != invite.port => {
                        warnings.push(format!(
                            "A porta {} estava ocupada (outro NPC aberto?). {} agora usa a {port}: gere convites novos.",
                            invite.port, saved.name
                        ));
                        invite.port = port;
                        port_changed = true;
                    }
                    Ok(_) => {}
                    Err(e) => warnings.push(format!("Não consegui ligar o servidor {}: {e:#}", saved.name)),
                }
            }
            let mut s = ServerConn::new(id, invite, saved.name);
            s.hosted = saved.host_dir;
            s.muted = saved.muted;
            s.load_cache(&user);
            self.data.servers.push(s);
            let idx = self.data.servers.len() - 1;
            self.connect(idx, false);
        }
        if port_changed {
            self.save_list();
        }
        warnings
    }

    /// Liga o host embutido de um servidor. Devolve a porta em que ficou.
    fn start_host(&mut self, id: u64, dir: &std::path::Path, port: u16) -> anyhow::Result<u16> {
        let net = self.net.as_ref().ok_or_else(|| anyhow::anyhow!("rede indisponível"))?;
        let running = net.block_on(start_hosting(dir, port))?;
        let port = running.local_addr.port();
        self.hosts.insert(id, running);
        Ok(port)
    }

    fn stop_host(&mut self, id: u64) {
        if let (Some(r), Some(net)) = (self.hosts.remove(&id), &self.net) {
            net.block_on(r.shutdown());
        }
    }

    /// Guarda o último estado de cada servidor para mostrar mesmo sem conexão.
    fn save_caches(&mut self, only_dirty: bool) {
        if self.demo {
            return;
        }
        let Some(user) = self.username() else { return };
        for s in &mut self.data.servers {
            if (s.dirty || !only_dirty)
                && !s.joining
                && let Err(e) = s.save_cache(&user)
            {
                npc_client::errlog::note(format!("Não consegui salvar o cache de {}: {e:#}", s.name));
            }
        }
    }

    /// Desconecta de tudo e desliga os hosts deste app (sair da conta ou fechar o app).
    fn disconnect_all(&mut self) {
        self.save_caches(false);
        self.data.servers.clear(); // largar os `tx` encerra as conexões
        let ids: Vec<u64> = self.hosts.keys().copied().collect();
        for id in ids {
            self.stop_host(id);
        }
    }
}

/// Liga um host embutido e já libera a porta: no firewall do PC e no roteador (UPnP),
/// os dois em segundo plano.
async fn start_hosting(dir: &std::path::Path, port: u16) -> anyhow::Result<npc_host::Running> {
    let mut r = npc_host::start_on_free_port(dir, port).await?;
    r.enable_firewall();
    r.enable_upnp();
    Ok(r)
}

/// Monta o texto do convite com o endereço escolhido e explica para quem ele funciona.
fn render_invite(app: &AppState, c: &mut Ctx) {
    use npc_host::upnp::UpnpStatus;
    let Some((sid, code)) = c.invite_code.clone() else { return };
    let Some(idx) = c.data.index_of(sid) else { return };
    let s = &c.data.servers[idx];
    let routes = if s.hosted.is_some() {
        let upnp = c.hosts.get(&sid).map(|r| r.upnp_status()).unwrap_or(UpnpStatus::Off);
        let firewall = c.hosts.get(&sid).map(|r| r.firewall_status().text()).unwrap_or_default();
        let router: &str = match &upnp {
            UpnpStatus::Open { .. } => "",
            UpnpStatus::Trying => {
                "Tentando abrir a porta no roteador (UPnP)... feche e abra o convite em alguns segundos."
            }
            UpnpStatus::BehindCgnat { .. } => {
                "Sua operadora usa CGNAT: amigos de outras casas não alcançam este PC direto. Use o Tailscale."
            }
            UpnpStatus::Failed(_) | UpnpStatus::Off => {
                "O roteador não abriu a porta sozinho (UPnP desligado?). Para amigos de outras casas, use o Tailscale."
            }
        };
        let text = [firewall.as_str(), router].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join("\n");
        app.set_invite_upnp(text.into());
        npc_host::address_choices(&upnp)
    } else {
        // Servidor de outra pessoa: o convite usa o mesmo endereço que eu uso
        app.set_invite_upnp(SharedString::new());
        vec![("Convite", s.invite.host.clone())]
    };
    let route = (app.get_invite_route().max(0) as usize).min(routes.len() - 1);
    let inv = Invite { host: routes[route].1.clone(), port: s.invite.port, code, fingerprint: s.invite.fingerprint };
    let labels: Vec<SharedString> = routes.iter().map(|(l, _)| (*l).into()).collect();
    c.invite_routes = routes;
    app.set_invite_route(route as i32);
    app.set_invite_routes(model(labels));
    app.set_invite_hint(npc_host::address_hint(&inv.host).into());
    app.set_invite_text(inv.to_string().into());
    app.set_invite_busy(false);
}

/// Mostra um erro (aviso vermelho) e anota em `npc-erros.log`.
pub(crate) fn show_error(app: &AppState, msg: impl Into<String>) {
    npc_client::errlog::report(msg);
    pump_errors(app);
}

thread_local! {
    /// Erros esperando a vez de aparecer (um por vez).
    static ERRORS: RefCell<std::collections::VecDeque<String>> = const { RefCell::new(std::collections::VecDeque::new()) };
}

/// Pega os erros novos (de qualquer thread) e mostra o próximo, se a tela estiver livre.
fn pump_errors(app: &AppState) {
    ERRORS.with(|q| {
        let mut q = q.borrow_mut();
        q.extend(npc_client::errlog::take());
        if app.get_error_toast().is_empty()
            && let Some(m) = q.pop_front()
        {
            app.set_error_toast(m.into());
        }
    });
}

/// Mudo, ensurdecido e filtro de ruído salvos desta conta.
fn apply_my_voice(app: &AppState, prefs: &VoicePrefs) {
    app.set_muted(prefs.self_muted || prefs.self_deafened);
    app.set_deafened(prefs.self_deafened);
    app.set_noise_suppression(!prefs.noise_filter_off);
    // Aperte para falar (só onde dá para ler o teclado com o jogo na frente)
    let ptt = prefs.push_to_talk && hotkey::SUPPORTED;
    app.set_push_to_talk(ptt);
    app.set_ptt_key(prefs.ptt_hotkey().to_string().into());
    hotkey::set(ptt.then(|| prefs.ptt_hotkey()));
}

/// Alguém me mencionou. Com o app em outra janela: notificação do sistema. Com o app na frente,
/// mas em outro canal: aviso dentro do app. No canal aberto: nada (já estou vendo).
/// "Não perturbe" não avisa.
fn notify_mention(app: &AppState, c: &Ctx, idx: usize, m: &Message) {
    if c.demo || c.my_status == "dnd" {
        return;
    }
    let s = &c.data.servers[idx];
    let viewing =
        app.get_page() == "server" && app.get_current_server() == idx as i32 && s.current_channel == Some(m.channel_id);
    let focused = npc_client::notify::app_focused();
    if focused && viewing {
        return;
    }
    let me = c.me();
    let who = ui_models::display_name(s, m.author_id, &me).unwrap_or_else(|| "Alguém".into());
    let ch = s.channels.iter().find(|x| x.id == m.channel_id).map(|x| x.name.as_str()).unwrap_or("");
    if focused {
        app.set_toast(format!("{who} mencionou você em #{ch} ({})", s.name).into());
        return;
    }
    let text = m
        .content
        .as_deref()
        .map(|t| npc_client::mentions::decode(t, |id| ui_models::display_name(s, id, &me)))
        .unwrap_or_default();
    let body = if text.is_empty() { "mandou uma imagem".to_string() } else { npc_client::notify::short(&text, 140) };
    npc_client::notify::show(&format!("{who} em #{ch} · {}", s.name), &body);
}

/// Texto digitado → texto para o host (`@Nome` vira `<@id>`).
fn mention_text(s: &ServerConn, my_name: &str, text: &str) -> String {
    let my_id = s.me.as_ref().map(|u| u.id);
    let names: Vec<(i64, &str)> =
        s.members.iter().map(|m| (m.id, if Some(m.id) == my_id { my_name } else { m.display_name.as_str() })).collect();
    npc_client::mentions::encode(text, &names)
}

/// Mostra (ou tira) a imagem escolhida para enviar.
fn set_attachment(app: &AppState, img: Option<&npc_client::images::Prepared>) {
    app.set_attachment_busy(false);
    match img.and_then(|i| ui_models::preview_image(&i.jpeg).map(|p| (i, p))) {
        Some((i, preview)) => {
            app.set_attachment(preview);
            app.set_attachment_info(format!("{}×{} · {} KB", i.width, i.height, i.jpeg.len().div_ceil(1024)).into());
            app.set_has_attachment(true);
        }
        None => {
            app.set_has_attachment(false);
            app.set_attachment(Default::default());
            app.set_attachment_info(SharedString::new());
        }
    }
}

/// Mostra a minha foto de perfil na interface.
fn apply_my_avatar(app: &AppState, c: &Ctx) {
    let pic = ui_models::avatar_image(c.my_avatar);
    app.set_my_has_picture(pic.is_some());
    app.set_my_picture(pic.unwrap_or_default());
}

/// Foto escolhida → PNG quadrado pequeno (recorta o centro). Diminui até caber no limite.
fn avatar_png(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let img = image::load_from_memory(bytes).map_err(|_| anyhow::anyhow!("não consegui abrir essa imagem"))?;
    for size in [96u32, 72, 56] {
        let small = img.resize_to_fill(size, size, image::imageops::FilterType::Lanczos3);
        let mut out = std::io::Cursor::new(Vec::new());
        small.write_to(&mut out, image::ImageFormat::Png)?;
        let out = out.into_inner();
        if out.len() <= npc_common::protocol::MAX_AVATAR_BYTES {
            return Ok(out);
        }
    }
    anyhow::bail!("imagem complexa demais para virar foto de perfil")
}

/// Troca (ou tira, com `None`) a minha foto: salva, avisa todos os servidores e redesenha.
fn set_my_avatar(ui: &AppWindow, c: &mut Ctx, png: Option<Vec<u8>>) -> anyhow::Result<()> {
    npc_client::avatars::set_mine(png.as_deref())?;
    c.my_avatar = png.as_deref().map(npc_common::protocol::avatar_id);
    for s in &c.data.servers {
        s.send(ClientMsg::SetAvatar { png: png.clone() });
    }
    apply_my_avatar(&ui.global::<AppState>(), c);
    // O arquivo do perfil leva a foto junto
    if let Some(id) = c.identity.lock().unwrap().as_ref().filter(|i| i.can_export())
        && let Err(e) = profile::profile_file_bytes(id)
    {
        npc_client::errlog::note(format!("Não consegui atualizar o arquivo do perfil: {e:#}"));
    }
    redraw(ui, c);
    Ok(())
}

fn redraw(ui: &AppWindow, ctx: &Ctx) {
    refresh(ui, &ctx.data, &ctx.me());
    refresh_voice(ui, ctx);
}

/// Atualiza a lista da call (quem está e quem está falando) e os volumes do motor de áudio.
/// No modo demo a lista é simulada.
fn refresh_voice(ui: &AppWindow, ctx: &Ctx) {
    if ctx.demo {
        return;
    }
    let app = ui.global::<AppState>();
    let (vs, vc) = (app.get_voice_server(), app.get_voice_channel());
    let Some(s) = (vs >= 0).then(|| ctx.data.servers.get(vs as usize)).flatten() else { return };
    let (speaking, me_speaking) = match &ctx.voice {
        Some(v) => (v.speaking_peers(), v.me_speaking()),
        None => (vec![], false),
    };
    let parts = voice_participants(s, vc as i64, &ctx.me(), &speaking, me_speaking, &ctx.voice_prefs);
    if let Some(v) = &ctx.voice {
        for m in s.voice.iter().filter(|m| m.channel_id == vc as i64) {
            if let Some(u) = s.member(m.user_id) {
                v.set_volume(m.user_id, ctx.voice_prefs.effective(&u.public_key.to_hex()));
            }
        }
    }
    app.set_force_muted(parts.iter().any(|p| p.me && p.forced));
    if let Some(me) = s.me.as_ref() {
        app.set_my_share_viewers(ui_models::share_viewers(s, vc as i64, me.id).into());
    }
    let watching = app.get_watching();
    app.set_watching_viewers(if watching >= 0 {
        ui_models::share_viewers(s, vc as i64, watching as i64).into()
    } else {
        SharedString::new()
    });

    // Mesmas pessoas na mesma ordem: atualiza só as linhas que mudaram (assim o menu ⋮
    // aberto não fecha a cada atualização de "quem está falando")
    let old = app.get_participants();
    let same_people = old.row_count() == parts.len()
        && parts.iter().enumerate().all(|(i, p)| old.row_data(i).is_some_and(|o| o.id == p.id));
    if same_people {
        for (i, p) in parts.into_iter().enumerate() {
            if old.row_data(i).as_ref() != Some(&p) {
                old.set_row_data(i, p);
            }
        }
    } else {
        app.set_participants(model(parts));
    }
}

/// Servidor aberto na tela (índice e referência).
fn current(ui: &AppWindow, ctx: &mut Ctx) -> Option<usize> {
    let i = ui.global::<AppState>().get_current_server();
    (i >= 0 && (i as usize) < ctx.data.servers.len()).then_some(i as usize)
}

fn main() -> Result<(), slint::PlatformError> {
    let snapshot = std::env::var("NPC_SNAPSHOT").ok().map(|p| (p, snapshot::install()));
    let demo = snapshot.is_some() || std::env::var_os("NPC_DEMO").is_some();
    let ui = AppWindow::new()?;
    let app = ui.global::<AppState>();
    app.set_demo(demo);

    // ---------- Identidade e perfil ----------
    // No modo demo usa uma identidade descartável, sem tocar no disco.
    let loaded = if demo {
        Some(Identity::generate())
    } else {
        Identity::load(&Identity::default_path()).unwrap_or_else(|e| {
            eprintln!("Aviso: {e:#}. Crie uma conta ou abra o arquivo do seu perfil.");
            None
        })
    };
    let profile = if demo {
        Profile {
            name: "Marina".into(),
            bio: "Jogando e conversando 🎮".into(),
            status: "online".into(),
            color: ME_COLOR,
        }
    } else {
        load_profile()
    };

    if !demo {
        hotkey::start_watcher();
        // Cache de imagens do chat dentro do limite (em segundo plano)
        std::thread::spawn(|| npc_client::images::prune(npc_client::images::MAX_CACHE_BYTES));
    }
    let net = if demo {
        None
    } else {
        match Net::new() {
            Ok(n) => Some(n),
            Err(e) => {
                npc_client::errlog::report(format!("Não consegui iniciar a rede: {e}"));
                None
            }
        }
    };

    let ctx = Rc::new(RefCell::new(Ctx {
        data: if demo { demo::build(&profile.name) } else { AppData::default() },
        demo,
        net,
        identity: Arc::new(Mutex::new(loaded)),
        events: Arc::new(Mutex::new(Vec::new())),
        emit: None,
        my_name: profile.name.clone(),
        my_color: rgb(profile.color),
        my_avatar: if demo { None } else { npc_client::avatars::my_id() },
        my_status: profile.status.clone(),
        rng: 0x1234_5678,
        hosts: HashMap::new(),
        invite_code: None,
        invite_routes: vec![],
        voice: None,
        voice_prefs: VoicePrefs::default(),
        mic_test: None,
        sharer: None,
        share_announced: false,
        viewer: None,
        attachment: None,
        viewing_image: None,
    }));

    // A rede chama `emit` (de outra thread): guarda o evento e acorda a interface.
    {
        let mut c = ctx.borrow_mut();
        let (events, weak) = (c.events.clone(), ui.as_weak());
        c.emit = Some(Arc::new(move |id, ev| {
            let first = {
                let mut q = events.lock().unwrap();
                q.push((id, ev));
                q.len() == 1
            };
            if first {
                let _ = weak.upgrade_in_event_loop(|ui| ui.global::<AppState>().invoke_net_poll());
            }
        }));
    }

    {
        let mut c = ctx.borrow_mut();
        app.set_my_name(profile.name.as_str().into());
        app.set_my_initials(initials(&profile.name).into());
        app.set_my_color(c.my_color);
        app.set_my_bio(profile.bio.as_str().into());
        app.set_my_status(profile.status.as_str().into());
        apply_my_avatar(&app, &c);
        let id_info =
            c.identity.lock().unwrap().as_ref().map(|i| (i.username().to_string(), i.public_key(), i.backed_up()));
        if let Some((user, pk, backed_up)) = id_info {
            app.set_my_username(user.into());
            app.set_my_fingerprint(pk.fingerprint().into());
            app.set_my_backed_up(backed_up || demo);
            if !backed_up && !demo {
                app.set_dialog("backup-reminder".into());
            }
            app.set_logged_in(true);
            let warning = c.connect_saved().into_iter().next();
            apply_my_voice(&app, &c.voice_prefs);
            if let Some(w) = warning {
                show_error(&app, w);
            }
        }
        redraw(&ui, &c);
    }

    // ---------- Eventos da rede ----------
    app.on_net_poll({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let events: Vec<(u64, NetEvent)> = std::mem::take(&mut *c.events.lock().unwrap());
            let mut list_changed = false;
            for (id, ev) in events {
                let Some(idx) = c.data.index_of(id) else { continue };
                let was_joining = c.data.servers[idx].joining;
                if let NetEvent::Msg(ServerMsg::Error { message, .. }) = &ev {
                    show_error(&app, format!("{}: {message}", c.data.servers[idx].name));
                    app.set_invite_busy(false);
                }
                // Conexão: avisa quando cai, quando não consegue conectar e quando desiste
                // (as novas tentativas com o mesmo erro não repetem o aviso)
                match &ev {
                    NetEvent::Disconnected(why) | NetEvent::Fatal(why)
                        if !c.data.servers[idx].joining
                            && !settings::is_paused(&c, &c.data.servers[idx])
                            && c.data.servers[idx].status != ConnStatus::Offline(why.clone()) =>
                    {
                        let s = &c.data.servers[idx];
                        let text = if s.status == ConnStatus::Online {
                            format!("Caiu a conexão com {}: {why}", s.name)
                        } else {
                            format!("{}: {why}", s.name)
                        };
                        show_error(&app, text);
                    }
                    _ => {}
                }
                if let NetEvent::Msg(ServerMsg::InviteCreated { code }) = &ev {
                    if app.get_dialog() == "invite" && app.get_current_server() == idx as i32 {
                        c.invite_code = Some((id, code.clone()));
                        render_invite(&app, &mut c);
                    }
                    continue;
                }
                if let NetEvent::Msg(ServerMsg::KeyframeNeeded) = &ev {
                    if let Some(s) = &c.sharer {
                        s.request_key();
                    }
                    continue;
                }
                if let NetEvent::Msg(ServerMsg::Invites(list)) = &ev {
                    app.set_invites(model(settings::invite_items(list)));
                    app.set_invites_loading(false);
                    continue;
                }
                let server_updated = matches!(ev, NetEvent::Msg(ServerMsg::ServerUpdated(_)));
                if let NetEvent::Msg(ServerMsg::Bans(list)) = &ev {
                    let items: Vec<BanItem> = list
                        .iter()
                        .map(|b| BanItem {
                            key: b.public_key.to_hex().into(),
                            name: b.display_name.as_str().into(),
                            reason: b.reason.clone().unwrap_or_default().into(),
                            date: util::format_time(b.created_at).into(),
                        })
                        .collect();
                    app.set_bans(model(items));
                    app.set_bans_loading(false);
                    continue;
                }
                if let NetEvent::Msg(m @ ServerMsg::Removed { .. }) = &ev
                    && let Some(why) = npc_client::net::removed_reason(m)
                {
                    app.set_toast(why.into());
                }
                let join_failed = match &ev {
                    NetEvent::JoinFailed(m) if was_joining => Some(m.clone()),
                    _ => None,
                };
                let welcomed = matches!(ev, NetEvent::Welcome(_));
                // Como eu estava na call antes desta atualização (para notar ações de um admin)
                let my_voice = |s: &ServerConn| {
                    let me = s.me.as_ref()?.id;
                    s.voice.iter().find(|v| v.user_id == me).copied()
                };
                let voice_before = matches!(ev, NetEvent::Msg(ServerMsg::VoiceStates(_)))
                    .then(|| my_voice(&c.data.servers[idx]))
                    .flatten();
                let voice_changed = matches!(ev, NetEvent::Msg(ServerMsg::VoiceStates(_)));
                if let NetEvent::Msg(ServerMsg::MessageCreated(m)) = &ev
                    && c.data.servers[idx].mentions_me(m)
                {
                    notify_mention(&app, &c, idx, m);
                }
                let changed = c.data.servers[idx].apply(ev);
                if voice_changed && app.get_voice_server() == idx as i32 {
                    share::check_watching(&mut c, &app);
                }
                if server_updated && app.get_page() == "settings" && app.get_current_server() == idx as i32 {
                    settings::load_fields(&app, &c.data.servers[idx]);
                }
                if let Some(before) = voice_before
                    && app.get_voice_server() == idx as i32
                {
                    match my_voice(&c.data.servers[idx]) {
                        None => {
                            c.stop_voice(&ui);
                            app.set_toast("Um admin tirou você da call".into());
                        }
                        Some(now) if now.forced && !before.forced => {
                            app.set_toast("Um admin mutou você nesta call".into())
                        }
                        Some(now) if !now.forced && before.forced => app.set_toast("Um admin tirou o seu mudo".into()),
                        _ => {}
                    }
                }

                if let Some(reason) = join_failed {
                    // Convite não funcionou: tira da lista e mostra o erro no diálogo
                    let s = c.data.servers.remove(idx);
                    if let Some(dir) = s.hosted {
                        // Servidor recém-criado que não abriu: desfaz
                        c.stop_host(s.id);
                        let _ = delete_host_dir(&dir);
                    }
                    app.set_join_busy(false);
                    app.set_join_error(reason.into());
                    continue;
                }
                if welcomed && !was_joining && app.get_voice_server() == idx as i32 {
                    // Reconectou no meio da call: entra de novo no mesmo canal
                    let ch = app.get_voice_channel() as i64;
                    let (muted, deafened) = (app.get_muted(), app.get_deafened());
                    let s = &mut c.data.servers[idx];
                    s.send(ClientMsg::JoinVoice { channel_id: ch });
                    if muted || deafened {
                        s.send(ClientMsg::VoiceFlags { muted, deafened });
                    }
                    // A tela também volta: a minha e a que eu assistia
                    if c.share_announced {
                        c.data.servers[idx].send(ClientMsg::StartShare);
                    }
                    if let Some(author) = c.viewer.as_ref().map(|v| v.author) {
                        c.data.servers[idx].send(ClientMsg::WatchShare { user_id: Some(author) });
                    }
                }
                if app.get_voice_server() == idx as i32 && matches!(c.data.servers[idx].status, ConnStatus::Failed(_)) {
                    c.stop_voice(&ui);
                }
                if welcomed {
                    list_changed = true;
                    if was_joining {
                        app.set_join_busy(false);
                        app.set_join_error(SharedString::new());
                        app.set_dialog(SharedString::new());
                        app.set_current_server(idx as i32);
                        app.set_page("server".into());
                        let s = &c.data.servers[idx];
                        app.set_toast(if s.hosted.is_some() {
                            format!("Servidor {} criado! Chame a galera em \"Convidar pessoas\"", s.name).into()
                        } else {
                            format!("Você entrou em {}!", s.name).into()
                        });
                    }
                }
                // Chegou mensagem no canal que estou vendo: marca como lida
                let viewing = app.get_page() == "server" && app.get_current_server() == idx as i32;
                if viewing
                    && let Some(ch) = changed.messages
                    && Some(ch) == c.data.servers[idx].current_channel
                {
                    c.data.servers[idx].mark_read(ch);
                }
            }
            if list_changed {
                c.save_list();
            }
            settings::mark_paused(&mut c);
            redraw(&ui, &c);
        }
    });

    // ---------- Navegação ----------
    app.on_open_server({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |i| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(s) = c.data.servers.get_mut(i as usize) else { return };
            app.set_editing_id(-1);
            app.set_current_server(i);
            app.set_page("server".into());
            if s.current_channel.is_none() {
                s.current_channel = s.first_text_channel();
            }
            if let Some(ch) = s.current_channel {
                s.mark_read(ch);
            }
            redraw(&ui, &c);
        }
    });

    app.on_go_home({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            app.set_current_server(-1);
            app.set_page("home".into());
            redraw(&ui, &ctx.borrow());
        }
    });

    app.on_open_channel({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |ch| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            ui.global::<AppState>().set_editing_id(-1);
            // Assistindo uma tela: o chat aparece e a tela vai para a janelinha
            if ui.global::<AppState>().get_watching() >= 0 {
                ui.global::<AppState>().set_screen_minimized(true);
            }
            let s = &mut c.data.servers[idx];
            s.current_channel = Some(ch as i64);
            s.mark_read(ch as i64);
            redraw(&ui, &c);
        }
    });

    // ---------- Mensagens ----------
    app.on_send_message({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |text| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let demo = c.demo;
            let Some(idx) = current(&ui, &mut c) else { return };
            let text = mention_text(&c.data.servers[idx], &c.my_name, text.trim());
            let attachment = c.attachment.take();
            set_attachment(&app, None);
            let s = &mut c.data.servers[idx];
            let Some(ch) = s.current_channel else { return };
            if let Some(img) = attachment {
                // Guarda já a minha imagem: aparece assim que o host confirmar, sem baixar de volta
                let id = match npc_client::images::store(&img.jpeg) {
                    Ok(id) => id,
                    Err(e) => return show_error(&app, format!("Não consegui usar essa imagem: {e:#}")),
                };
                let (width, height) = (img.width, img.height);
                if demo {
                    let m = Message {
                        id: s.messages.get(&ch).and_then(|v| v.last()).map(|m| m.id + 1).unwrap_or(1),
                        channel_id: ch,
                        author_id: s.me.as_ref().map(|u| u.id).unwrap_or(0),
                        content: Some(text),
                        created_at: chrono::Local::now().timestamp_millis(),
                        edited_at: None,
                        hidden: false,
                        image: Some(npc_common::protocol::ImageRef { id, width, height }),
                    };
                    s.apply(NetEvent::Msg(ServerMsg::MessageCreated(m)));
                } else if !s.send(ClientMsg::SendImage { channel_id: ch, content: text, jpeg: img.jpeg, width, height })
                {
                    app.set_toast("Sem conexão com o host. A imagem não foi enviada.".into());
                }
                redraw(&ui, &c);
                return;
            }
            if text.is_empty() {
                return;
            }
            if demo {
                // Sem rede: a mensagem entra direto, como se o host tivesse respondido
                let id = s.messages.get(&ch).and_then(|v| v.last()).map(|m| m.id + 1).unwrap_or(1);
                let author_id = s.me.as_ref().map(|u| u.id).unwrap_or(0);
                let created_at = chrono::Local::now().timestamp_millis();
                let m = Message {
                    id,
                    channel_id: ch,
                    author_id,
                    content: Some(text),
                    created_at,
                    edited_at: None,
                    hidden: false,
                    image: None,
                };
                s.apply(NetEvent::Msg(ServerMsg::MessageCreated(m)));
            } else if !s.send(ClientMsg::SendMessage { channel_id: ch, content: text }) {
                app.set_toast("Sem conexão com o host. A mensagem não foi enviada.".into());
            }
            // No modo real, a mensagem aparece quando o host confirmar (MessageCreated)
            redraw(&ui, &c);
        }
    });

    // Sugestões ao digitar @ (membros do servidor aberto, menos eu)
    app.on_composer_edited({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |text| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let options = match (npc_client::mentions::typing(&text), current(&ui, &mut c)) {
                (Some(q), Some(idx)) => {
                    let s = &c.data.servers[idx];
                    let my_id = s.me.as_ref().map(|u| u.id);
                    let q = q.to_lowercase();
                    let mut found: Vec<_> = s
                        .members
                        .iter()
                        .filter(|m| Some(m.id) != my_id)
                        .filter_map(|m| {
                            let n = m.display_name.to_lowercase();
                            // Começa com o que foi digitado vem antes de só conter
                            if n.starts_with(&q) {
                                Some((0, !m.online, n, m))
                            } else if n.contains(&q) {
                                Some((1, !m.online, n, m))
                            } else {
                                None
                            }
                        })
                        .collect();
                    found.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
                    found
                        .into_iter()
                        .take(6)
                        .map(|(_, _, _, m)| {
                            let pic = ui_models::avatar_image(m.avatar);
                            MentionOption {
                                name: m.display_name.as_str().into(),
                                initials: initials(&m.display_name).into(),
                                color: color_for(&m.public_key),
                                has_picture: pic.is_some(),
                                picture: pic.unwrap_or_default(),
                            }
                        })
                        .collect()
                }
                _ => vec![],
            };
            app.set_mention_options(model(options));
        }
    });
    app.on_pick_mention(|text, name| npc_client::mentions::complete(&text, &name).into());

    // ---------- Imagens no chat ----------
    app.on_pick_image({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let (ui, ctx) = (ui.clone(), ctx.clone());
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Enviar imagem")
                    .add_filter("Imagens", &["png", "jpg", "jpeg", "webp", "gif", "bmp"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                if let Some(ui) = ui.upgrade() {
                    ui.global::<AppState>().set_attachment_busy(true);
                }
                // Reduzir e comprimir demora um pouco: fora da interface
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(npc_client::images::prepare(&bytes));
                });
                let result = rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("falhou ao preparar")));
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                match result {
                    Ok(img) => {
                        set_attachment(&app, Some(&img));
                        ctx.borrow_mut().attachment = Some(img);
                    }
                    Err(e) => {
                        set_attachment(&app, None);
                        show_error(&app, format!("Não consegui usar essa imagem: {e:#}"));
                    }
                }
            });
        }
    });
    app.on_clear_attachment({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            ctx.borrow_mut().attachment = None;
            set_attachment(&ui.unwrap().global::<AppState>(), None);
        }
    });
    app.on_open_image({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |key| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let Some(id) = hex::decode(key.as_str()).ok().and_then(|v| <[u8; 8]>::try_from(v).ok()) else { return };
            let Some((img, w, h)) = ui_models::full_image(&id) else { return };
            app.set_viewer_image(img);
            app.set_viewer_w(w as i32);
            app.set_viewer_h(h as i32);
            app.set_viewer_open(true);
            ctx.borrow_mut().viewing_image = Some(id);
        }
    });
    app.on_save_image({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let Some(id) = ctx.borrow().viewing_image else { return };
            let Some(bytes) = npc_client::images::load(&id) else { return };
            let ui = ui.clone();
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Salvar imagem")
                    .set_directory(dirs::download_dir().unwrap_or_default())
                    .set_file_name(format!("imagem-{}.jpg", hex::encode(&id[..4])))
                    .add_filter("JPEG", &["jpg"])
                    .save_file()
                    .await
                else {
                    return;
                };
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                match std::fs::write(file.path(), &bytes) {
                    Ok(()) => app.set_toast(format!("Imagem salva em {}", file.path().display()).into()),
                    Err(e) => show_error(&app, format!("Não consegui salvar a imagem: {e}")),
                }
            });
        }
    });

    app.on_load_older({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            let s = &c.data.servers[idx];
            let Some(ch) = s.current_channel else { return };
            let before = s.messages.get(&ch).and_then(|v| v.first()).map(|m| m.id);
            s.send(ClientMsg::FetchHistory { channel_id: ch, before, limit: 50 });
        }
    });

    app.on_edit_message({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id, text| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let demo = c.demo;
            let Some(idx) = current(&ui, &mut c) else { return };
            let text = mention_text(&c.data.servers[idx], &c.my_name, text.trim());
            let s = &mut c.data.servers[idx];
            // Mensagem com imagem pode ficar só com a imagem
            let has_image = s
                .current_channel
                .and_then(|ch| s.messages.get(&ch))
                .and_then(|v| v.iter().find(|m| m.id == id as i64))
                .is_some_and(|m| m.image.is_some());
            if text.is_empty() && !has_image {
                app.set_pending_delete(id);
                app.set_dialog("delete-message".into());
                return;
            }
            if demo {
                let Some(ch) = s.current_channel else { return };
                let old = s.messages.get(&ch).and_then(|v| v.iter().find(|m| m.id == id as i64)).cloned();
                if let Some(mut m) = old {
                    m.content = Some(text);
                    m.edited_at = Some(chrono::Local::now().timestamp_millis());
                    s.apply(NetEvent::Msg(ServerMsg::MessageEdited(m)));
                }
            } else if !s.send(ClientMsg::EditMessage { message_id: id as i64, content: text }) {
                app.set_toast("Sem conexão com o host. A edição não foi salva.".into());
            }
            redraw(&ui, &c);
        }
    });

    app.on_delete_message({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let demo = c.demo;
            let Some(idx) = current(&ui, &mut c) else { return };
            let s = &mut c.data.servers[idx];
            if demo {
                if let Some(ch) = s.current_channel {
                    s.apply(NetEvent::Msg(ServerMsg::MessageDeleted { channel_id: ch, message_id: id as i64 }));
                }
            } else if !s.send(ClientMsg::DeleteMessage { message_id: id as i64 }) {
                app.set_toast("Sem conexão com o host. A mensagem não foi apagada.".into());
            }
            redraw(&ui, &c);
        }
    });

    // ---------- Servidores ----------
    app.on_join_invite({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |text| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            if c.demo {
                app.set_join_error("No modo demonstração o app não conecta em hosts.".into());
                return;
            }
            let invite = match Invite::parse(&text) {
                Ok(i) => i,
                Err(e) => {
                    app.set_join_error(format!("Convite inválido: {e}").into());
                    return;
                }
            };
            if let Some(idx) = c.data.find_by_fingerprint(&invite.fingerprint) {
                app.set_dialog(SharedString::new());
                app.set_join_error(SharedString::new());
                drop(c);
                app.invoke_open_server(idx as i32);
                app.set_toast("Você já está nesse servidor".into());
                return;
            }
            let id = c.data.new_id();
            let mut s = ServerConn::new(id, invite, "Entrando...".into());
            s.joining = true;
            c.data.servers.push(s);
            let idx = c.data.servers.len() - 1;
            c.connect(idx, true);
            app.set_join_busy(true);
            app.set_join_error(SharedString::new());
            redraw(&ui, &c);
        }
    });

    app.on_leave_server({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            if app.get_voice_server() == idx as i32 {
                drop(c);
                app.invoke_leave_voice();
                c = ctx.borrow_mut();
            }
            // Avisa o host que saí (somo da lista dos outros); depois largar o `tx` desconecta
            c.data.servers[idx].send(ClientMsg::Leave);
            let s = c.data.servers.remove(idx);
            if let Some(u) = c.username() {
                delete_cache(&u, &s.invite.fingerprint);
            }
            c.save_list();
            app.set_current_server(-1);
            app.set_page("home".into());
            app.set_toast(format!("Você saiu de {}", s.name).into());
            redraw(&ui, &c);
        }
    });

    app.on_create_invite({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            let s = &c.data.servers[idx];
            app.set_invite_text(SharedString::new());
            if c.demo {
                app.set_invite_text("npc://100.94.226.114:7777/K7P3MX9Q#4f1c…(modo demonstração)".into());
                app.set_invite_hint(npc_host::address_hint("100.94.226.114").into());
                app.set_invite_routes(model(vec!["Tailscale".into(), "Rede local".into()]));
                app.set_invite_upnp(
                    "O roteador não abriu a porta sozinho (UPnP desligado?). Para amigos de outras casas, use o Tailscale."
                        .into(),
                );
                return;
            }
            let expires_in_hours = match app.get_invite_expiry() {
                0 => Some(24),
                1 => Some(24 * 7),
                _ => None,
            };
            if s.send(ClientMsg::CreateInvite { max_uses: None, expires_in_hours }) {
                app.set_invite_busy(true);
                app.set_invite_hint(SharedString::new());
            } else {
                app.set_invite_busy(false);
                app.set_invite_hint("Sem conexão com o host: não dá para gerar convite agora.".into());
            }
        }
    });

    settings::install(&ui, &ctx);
    share::install(&ui, &ctx);

    app.on_invite_route_changed({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            render_invite(&ui.global::<AppState>(), &mut ctx.borrow_mut());
        }
    });

    // ---------- Moderação (dono) ----------
    let moderate = {
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |msg: ClientMsg| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            if c.demo {
                ui.global::<AppState>().set_toast("No modo demonstração não dá para moderar.".into());
            } else if !c.data.servers[idx].send(msg) {
                ui.global::<AppState>().set_toast("Sem conexão com o host.".into());
            }
        }
    };
    app.on_mute_member({
        let moderate = moderate.clone();
        move |id, minutes| moderate(ClientMsg::Mute { user_id: id as i64, minutes: minutes.max(0) as u32 })
    });
    app.on_kick_member({
        let moderate = moderate.clone();
        move |id| moderate(ClientMsg::Kick { user_id: id as i64 })
    });
    app.on_ban_member({
        let moderate = moderate.clone();
        move |id, reason| {
            let reason = reason.trim().to_string();
            moderate(ClientMsg::Ban { user_id: id as i64, reason: (!reason.is_empty()).then_some(reason) })
        }
    });
    app.on_open_bans({
        let (ui, moderate) = (ui.as_weak(), moderate.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            app.set_bans(model(vec![]));
            app.set_bans_loading(true);
            moderate(ClientMsg::ListBans);
        }
    });
    app.on_unban({
        let moderate = moderate.clone();
        move |key| {
            if let Ok(public_key) = npc_common::PublicKey::from_hex(&key) {
                moderate(ClientMsg::Unban { public_key });
            }
        }
    });

    app.on_create_server({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |name, desc| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            if c.demo {
                app.set_join_error("No modo demonstração o app não cria servidores.".into());
                return;
            }
            if let Err(e) = c.data.can_host_another() {
                app.set_join_error(e.into());
                return;
            }
            let Some(owner) = c.identity.lock().unwrap().as_ref().map(|i| i.public_key()) else { return };
            let Some(net) = &c.net else { return };
            // Cria a pasta e o banco do servidor e liga o host aqui dentro
            let dir = new_host_dir();
            let created = net
                .block_on(npc_host::init(&dir, &name, &desc, &owner))
                .and_then(|fp| Ok((fp, net.block_on(start_hosting(&dir, 0))?)));
            let (fp, running) = match created {
                Ok(x) => x,
                Err(e) => {
                    let _ = delete_host_dir(&dir);
                    app.set_join_error(format!("Não consegui criar o servidor: {e:#}").into());
                    return;
                }
            };
            let id = c.data.new_id();
            // O app fala com o próprio host pelo 127.0.0.1; o dono entra sem convite.
            let invite = Invite {
                host: "127.0.0.1".into(),
                port: running.local_addr.port(),
                code: String::new(),
                fingerprint: fp,
            };
            c.hosts.insert(id, running);
            let mut s = ServerConn::new(id, invite, name.trim().to_string());
            s.joining = true;
            s.hosted = Some(dir);
            c.data.servers.push(s);
            let idx = c.data.servers.len() - 1;
            c.connect(idx, true);
            app.set_join_busy(true);
            app.set_join_error(SharedString::new());
            redraw(&ui, &c);
        }
    });

    app.on_delete_server({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            if c.data.servers[idx].hosted.is_none() {
                return;
            }
            if app.get_voice_server() == idx as i32 {
                drop(c);
                app.invoke_leave_voice();
                c = ctx.borrow_mut();
            }
            let s = c.data.servers.remove(idx);
            c.stop_host(s.id);
            if let Some(u) = c.username() {
                delete_cache(&u, &s.invite.fingerprint);
            }
            let result = s.hosted.as_deref().map(delete_host_dir).unwrap_or(Ok(()));
            c.save_list();
            app.set_dialog(SharedString::new());
            app.set_current_server(-1);
            app.set_page("home".into());
            app.set_toast(match result {
                Ok(()) => format!("Servidor {} apagado", s.name).into(),
                Err(e) => format!("Servidor removido, mas a pasta não foi apagada: {e}").into(),
            });
            redraw(&ui, &c);
        }
    });

    // ---------- Voz (de verdade; simulada no modo demo) ----------
    let speak_timer = Rc::new(Timer::default());

    app.on_join_voice({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), speak_timer.clone());
        move |ch| {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui_s, &mut c) else { return };
            if app.get_voice_server() == idx as i32 && app.get_voice_channel() == ch {
                return;
            }
            let s = &c.data.servers[idx];
            let ch_name = s.channels.iter().find(|x| x.id == ch as i64).map(|x| x.name.clone()).unwrap_or_default();
            let label = format!("{ch_name} · {}", s.name);

            if c.demo {
                let my_id = s.me.as_ref().map(|u| u.id);
                let mut parts = vec![VoiceParticipant {
                    id: 0,
                    forced: false,
                    volume: 1.0,
                    local_muted: false,
                    can_moderate: false,
                    name: c.my_name.as_str().into(),
                    initials: initials(&c.my_name).into(),
                    color: c.my_color,
                    speaking: false,
                    muted: app.get_muted(),
                    me: true,
                    sharing: false,
                    viewers: SharedString::new(),
                    viewer_count: 0,
                    ..Default::default()
                }];
                // Demonstração: todo mundo na call, com um exemplo de cada situação
                for m in s.members.iter().filter(|m| Some(m.id) != my_id).take(8) {
                    let n = m.display_name.as_str();
                    parts.push(VoiceParticipant {
                        id: m.id as i32,
                        forced: n == "Gui",
                        volume: if n == "Bia" { 1.4 } else { 1.0 },
                        local_muted: n == "Carol",
                        can_moderate: true,
                        name: m.display_name.as_str().into(),
                        initials: initials(&m.display_name).into(),
                        color: color_for(&m.public_key),
                        speaking: false,
                        muted: n == "Rafa",
                        me: false,
                        sharing: n == "Lucas",
                        viewers: if n == "Lucas" { "Bia, Rafa".into() } else { SharedString::new() },
                        viewer_count: if n == "Lucas" { 2 } else { 0 },
                        ..Default::default()
                    });
                }
                app.set_voice_channel_name(label.into());
                app.set_voice_server(idx as i32);
                app.set_voice_channel(ch);
                app.set_sharing(false);
                app.set_participants(model(parts));

                // Simula quem está falando
                let (ui, ctx) = (ui.clone(), ctx.clone());
                timer.start(TimerMode::Repeated, std::time::Duration::from_millis(450), move || {
                    let Some(ui) = ui.upgrade() else { return };
                    let app = ui.global::<AppState>();
                    let parts = app.get_participants();
                    let mut c = ctx.borrow_mut();
                    for i in 0..parts.row_count() {
                        let mut p = parts.row_data(i).unwrap();
                        c.rng = c.rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let talk = (c.rng >> 24) % 3 == 0;
                        p.speaking = talk && !p.muted && !(p.me && app.get_deafened());
                        parts.set_row_data(i, p);
                    }
                });
                return;
            }

            if s.status != ConnStatus::Online {
                app.set_toast("Sem conexão com este servidor agora".into());
                return;
            }
            // Em call em outro servidor: sai de lá (o áudio vai por outra conexão)
            let switching_server = app.get_voice_server() >= 0 && app.get_voice_server() != idx as i32;
            if switching_server {
                c.stop_voice(&ui_s);
            }
            if c.voice.is_none() {
                let Some(link) = c.data.servers[idx].voice_link.clone() else { return };
                // O teste de microfone solta o microfone para a call
                c.mic_test = None;
                if app.get_dialog() == "mic-test" {
                    app.set_dialog(SharedString::new());
                }
                match VoiceEngine::start(link.out.clone()) {
                    Ok(engine) => {
                        engine.set_noise_filter(app.get_noise_suppression());
                        if let Some(w) = &engine.warning {
                            app.set_toast(w.as_str().into());
                        }
                        *link.sink.lock().unwrap() = Some(engine.incoming());
                        c.voice = Some(engine);
                    }
                    Err(e) => {
                        show_error(&app, format!("Não deu para entrar na call: {e:#}"));
                        return;
                    }
                }
            }
            c.data.servers[idx].send(ClientMsg::JoinVoice { channel_id: ch as i64 });
            app.set_voice_channel_name(label.into());
            app.set_voice_server(idx as i32);
            app.set_voice_channel(ch);
            app.set_sharing(false);
            c.send_voice_flags(&ui_s);
            refresh_voice(&ui_s, &c);

            // Quem está falando: lê os níveis do motor de áudio
            let (ui, ctx) = (ui.clone(), ctx.clone());
            timer.start(TimerMode::Repeated, std::time::Duration::from_millis(150), move || {
                let Some(ui) = ui.upgrade() else { return };
                let Ok(c) = ctx.try_borrow() else { return };
                let app = ui.global::<AppState>();
                let vs = app.get_voice_server();
                if let (Some(v), Some(s)) = (&c.voice, (vs >= 0).then(|| c.data.servers.get(vs as usize)).flatten()) {
                    let vc = app.get_voice_channel() as i64;
                    let ids: Vec<i64> = s.voice.iter().filter(|m| m.channel_id == vc).map(|m| m.user_id).collect();
                    v.retain_peers(&ids);
                }
                refresh_voice(&ui, &c);
            });
        }
    });

    app.on_leave_voice({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), speak_timer.clone());
        move || {
            timer.stop();
            let ui = ui.unwrap();
            ctx.borrow_mut().stop_voice(&ui);
            redraw(&ui, &ctx.borrow());
        }
    });

    app.on_set_peer_volume({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id, volume| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(key) = c.voice_peer_key(&ui, id as i64) else { return };
            c.voice_prefs.set_volume(&key, volume);
            c.save_voice_prefs();
            refresh_voice(&ui, &c);
        }
    });

    app.on_toggle_peer_local_mute({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(key) = c.voice_peer_key(&ui, id as i64) else { return };
            c.voice_prefs.toggle_muted(&key);
            c.save_voice_prefs();
            refresh_voice(&ui, &c);
        }
    });

    app.on_force_mute_peer({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id, muted| {
            let ui = ui.unwrap();
            let c = ctx.borrow();
            if let Some(i) = c.voice_server(&ui) {
                c.data.servers[i].send(ClientMsg::VoiceForceMute { user_id: id as i64, muted });
            }
        }
    });

    app.on_disconnect_peer({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |id| {
            let ui = ui.unwrap();
            let c = ctx.borrow();
            if let Some(i) = c.voice_server(&ui) {
                c.data.servers[i].send(ClientMsg::VoiceDisconnect { user_id: id as i64 });
            }
        }
    });

    let update_me = {
        let ui = ui.as_weak();
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let parts = app.get_participants();
            if parts.row_count() > 0 {
                let mut me = parts.row_data(0).unwrap();
                me.muted = app.get_muted();
                parts.set_row_data(0, me);
            }
        }
    };

    app.on_toggle_mute({
        let (ui, ctx, update_me) = (ui.as_weak(), ctx.clone(), update_me.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            if app.get_force_muted() {
                app.set_toast("Um admin mutou você nesta call".into());
            }
            let m = !app.get_muted();
            app.set_muted(m);
            if !m {
                app.set_deafened(false);
            }
            ctx.borrow_mut().send_voice_flags(&ui);
            update_me();
        }
    });

    app.on_toggle_deafen({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let d = !app.get_deafened();
            app.set_deafened(d);
            app.set_muted(d);
            ctx.borrow_mut().send_voice_flags(&ui);
            update_me();
        }
    });

    app.on_set_noise_filter({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |on| {
            let ui = ui.unwrap();
            ui.global::<AppState>().set_noise_suppression(on);
            let mut c = ctx.borrow_mut();
            for v in c.voice.iter().chain(c.mic_test.iter()) {
                v.set_noise_filter(on);
            }
            c.voice_prefs.noise_filter_off = !on;
            c.save_voice_prefs();
        }
    });

    // ---------- Foto de perfil ----------
    app.on_pick_avatar({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            if ctx.borrow().demo {
                ui.unwrap().global::<AppState>().set_toast("No modo demonstração não dá para trocar a foto.".into());
                return;
            }
            let (ui, ctx) = (ui.clone(), ctx.clone());
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Escolher foto de perfil")
                    .add_filter("Imagens", &["png", "jpg", "jpeg", "webp", "gif"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                let result = avatar_png(&bytes).and_then(|png| set_my_avatar(&ui, &mut ctx.borrow_mut(), Some(png)));
                match result {
                    Ok(()) => app.set_toast("Foto de perfil trocada".into()),
                    Err(e) => show_error(&app, format!("Não consegui usar essa foto: {e:#}")),
                }
            });
        }
    });
    app.on_remove_avatar({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            if let Err(e) = set_my_avatar(&ui, &mut ctx.borrow_mut(), None) {
                show_error(&ui.global::<AppState>(), format!("Não consegui tirar a foto: {e:#}"));
            }
        }
    });

    // ---------- Aperte para falar ----------
    app.set_ptt_supported(hotkey::SUPPORTED);
    app.on_set_push_to_talk({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |on| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            c.voice_prefs.push_to_talk = on && hotkey::SUPPORTED;
            c.save_voice_prefs();
            apply_my_voice(&ui.global::<AppState>(), &c.voice_prefs);
        }
    });
    let set_ptt_key = {
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |key: Option<hotkey::Hotkey>| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            app.set_ptt_capturing(false);
            let Some(key) = key else {
                app.set_toast("Essa tecla não dá para usar. Tente uma letra, número, F1–F12, Espaço ou um botão lateral do mouse.".into());
                return;
            };
            let mut c = ctx.borrow_mut();
            c.voice_prefs.ptt_key = key.to_string();
            c.save_voice_prefs();
            apply_my_voice(&app, &c.voice_prefs);
            app.set_toast(format!("Aperte para falar: {key}").into());
        }
    };
    app.on_set_ptt_key({
        let set_ptt_key = set_ptt_key.clone();
        move |text, shift, ctrl, alt| set_ptt_key(hotkey::Hotkey::from_slint(&text, shift, ctrl, alt))
    });
    app.on_set_ptt_mouse(move |back| set_ptt_key(Some(hotkey::Hotkey::mouse(back))));

    // Teste de microfone: usa o motor da call se estiver numa; senão abre só para medir
    let mic_timer = Rc::new(Timer::default());
    app.on_open_mic_test({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), mic_timer.clone());
        move || {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let (mic, speaker) = npc_client::voice::device_names();
            app.set_mic_name(mic.unwrap_or_default().into());
            app.set_speaker_name(speaker.unwrap_or_default().into());
            app.set_mic_level(0.0);
            app.set_mic_speaking(false);
            app.set_mic_error(SharedString::new());
            app.set_dialog("mic-test".into());
            {
                let mut c = ctx.borrow_mut();
                if c.demo {
                    app.set_mic_error("No modo demonstração o microfone não é aberto.".into());
                    return;
                }
                if c.voice.is_none() {
                    match VoiceEngine::mic_test() {
                        Ok(v) => {
                            v.set_noise_filter(app.get_noise_suppression());
                            c.mic_test = Some(v);
                        }
                        Err(e) => {
                            app.set_mic_error(format!("{e:#}").into());
                            return;
                        }
                    }
                }
            }
            let (ui, ctx) = (ui.clone(), ctx.clone());
            timer.start(TimerMode::Repeated, std::time::Duration::from_millis(50), move || {
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                let Ok(mut c) = ctx.try_borrow_mut() else { return };
                if app.get_dialog() != "mic-test" {
                    c.mic_test = None; // fechou a janelinha: solta o microfone
                    return;
                }
                let Some(v) = c.voice.as_ref().or(c.mic_test.as_ref()) else { return };
                let level = v.my_level();
                // -60 dB (silêncio) .. 0 dB (máximo) → 0..1
                let db = 20.0 * level.max(1e-6).log10();
                app.set_mic_level(((db + 60.0) / 60.0).clamp(0.0, 1.0));
                app.set_mic_speaking(v.me_speaking());
            });
        }
    });
    app.on_close_mic_test({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), mic_timer.clone());
        move || {
            timer.stop();
            ctx.borrow_mut().mic_test = None;
            ui.unwrap().global::<AppState>().set_dialog(SharedString::new());
        }
    });

    // ---------- Perfil ----------
    app.on_save_profile({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |name, bio, status| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let name = name.trim().to_string();
            if name.is_empty() {
                app.set_toast("O nome não pode ficar vazio".into());
                return;
            }
            let mut c = ctx.borrow_mut();
            let renamed = c.my_name != name;
            c.my_name = name.clone();
            c.my_color = app.get_my_color();
            c.my_status = status.to_string();
            let saved = save_profile(&Profile {
                name: name.clone(),
                bio: bio.to_string(),
                status: status.to_string(),
                color: color_hex(c.my_color),
            });
            app.set_my_name(name.as_str().into());
            app.set_my_initials(initials(&name).into());
            app.set_my_bio(bio);
            app.set_my_status(status);
            // O nome vai para os hosts no login: reconecta para todos verem o nome novo
            if renamed && !c.demo {
                for i in 0..c.data.servers.len() {
                    if c.data.servers[i].tx.is_some() {
                        c.connect(i, false);
                    }
                }
            }
            redraw(&ui, &c);
            app.set_toast(match saved {
                Ok(()) => "Perfil salvo".into(),
                Err(e) => format!("Não consegui salvar o perfil: {e}").into(),
            });
        }
    });

    // ---------- Conta: criar, abrir perfil, exportar perfil ----------
    app.on_username_problem(|user| match check_username(&user) {
        _ if user.trim().is_empty() => SharedString::new(),
        Ok(()) => SharedString::new(),
        Err(e) => e.into(),
    });
    app.on_password_problems(|user, pass| password_problems(&user, &pass).join(", ").into());

    app.on_create_account({
        let (ui, identity) = (ui.as_weak(), ctx.borrow().identity.clone());
        move |user, pass, confirm| {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            if pass != confirm {
                app.set_login_error("As senhas não conferem".into());
                return;
            }
            app.set_login_busy(true);
            app.set_login_error(SharedString::new());
            // O Argon2 leva ~0,5 s: roda fora da thread da interface para não travar a tela.
            let (ui, identity) = (ui.clone(), identity.clone());
            std::thread::spawn(move || {
                let result = Identity::create(&user, &pass).and_then(|id| {
                    id.save(&Identity::default_path())?;
                    Ok(id)
                });
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    let app = ui.global::<AppState>();
                    app.set_login_busy(false);
                    match result {
                        Ok(id) => {
                            *identity.lock().unwrap() = Some(id);
                            app.invoke_logged_in_done();
                        }
                        Err(e) => app.set_login_error(format!("{e:#}").into()),
                    }
                });
            });
        }
    });

    app.on_pick_profile_file({
        let ui = ui.as_weak();
        move || {
            let ui = ui.clone();
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Abrir arquivo de perfil")
                    .add_filter("Perfil do NPC", &[npc_common::identity::PROFILE_EXT])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                app.set_login_file(file.path().to_string_lossy().to_string().into());
                app.set_login_file_name(file.file_name().into());
                app.set_login_error(SharedString::new());
            });
        }
    });

    app.on_open_profile_file({
        let (ui, identity) = (ui.as_weak(), ctx.borrow().identity.clone());
        move |pass| {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let path = std::path::PathBuf::from(app.get_login_file().as_str());
            app.set_login_busy(true);
            app.set_login_error(SharedString::new());
            // O Argon2 leva ~0,5 s: roda fora da thread da interface para não travar a tela.
            // Grava o perfil e a chave aqui; o `logged_in_done` relê o perfil do disco.
            let (ui, identity) = (ui.clone(), identity.clone());
            std::thread::spawn(move || {
                let opened = std::fs::read(&path)
                    .map_err(|e| anyhow::anyhow!("não consegui ler o arquivo: {e}"))
                    .and_then(|bytes| Identity::import_profile(&bytes, &pass))
                    .and_then(|(id, extra)| {
                        let bundle: profile::ProfileBundle = serde_json::from_slice(&extra).unwrap_or_default();
                        bundle.apply(id.username())?;
                        id.save(&Identity::default_path())?;
                        Ok(id)
                    });
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    let app = ui.global::<AppState>();
                    app.set_login_busy(false);
                    match opened {
                        Ok(id) => {
                            *identity.lock().unwrap() = Some(id);
                            app.set_login_file(SharedString::new());
                            app.set_login_file_name(SharedString::new());
                            app.invoke_logged_in_done();
                        }
                        Err(e) => app.set_login_error(format!("{e:#}").into()),
                    }
                });
            });
        }
    });

    app.on_export_profile({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let identity = ctx.borrow().identity.clone();
            let Some(id) = identity.lock().unwrap().clone() else { return };
            // Gera o arquivo atualizado (rápido: a chave do arquivo já está calculada)
            let bytes = match profile::profile_file_bytes(&id) {
                Ok(b) => b,
                Err(e) => {
                    show_error(&app, format!("Não consegui gerar o arquivo do perfil: {e:#}"));
                    return;
                }
            };
            let file_name = format!("{}.{}", id.username(), npc_common::identity::PROFILE_EXT);
            let ui = ui.clone();
            let _ = slint::spawn_local(async move {
                let mut dialog = rfd::AsyncFileDialog::new()
                    .set_title("Exportar arquivo do perfil")
                    .set_file_name(&file_name)
                    .add_filter("Perfil do NPC", &[npc_common::identity::PROFILE_EXT]);
                if let Some(dir) = dirs::download_dir() {
                    dialog = dialog.set_directory(dir);
                }
                let Some(file) = dialog.save_file().await else { return };
                let result = npc_common::identity::write_private(file.path(), &bytes);
                let Some(ui) = ui.upgrade() else { return };
                let app = ui.global::<AppState>();
                match result {
                    Ok(()) => {
                        // Marca a conta como "com cópia" (some o aviso)
                        if let Some(id) = identity.lock().unwrap().as_mut() {
                            id.set_backed_up(true);
                            if let Err(e) = id.save(&Identity::default_path()) {
                                npc_client::errlog::note(format!("Não consegui salvar a identidade: {e:#}"));
                            }
                        }
                        app.set_my_backed_up(true);
                        app.set_toast(
                            format!(
                                "Perfil exportado em {}. Guarde uma cópia fora deste PC (pendrive, nuvem...).",
                                file.path().display()
                            )
                            .into(),
                        );
                    }
                    Err(e) => show_error(&app, format!("Não consegui salvar o arquivo do perfil: {e:#}")),
                }
            });
        }
    });

    app.on_logged_in_done({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some((user, pk, backed_up)) =
                c.identity.lock().unwrap().as_ref().map(|i| (i.username().to_string(), i.public_key(), i.backed_up()))
            else {
                return;
            };
            app.set_my_username(user.as_str().into());
            app.set_my_fingerprint(pk.fingerprint().into());
            app.set_my_backed_up(backed_up);
            if !backed_up {
                app.set_dialog("backup-reminder".into());
            }
            // Perfil que veio do arquivo (ou que já estava neste PC): aplica nome, cor, bio...
            if profile::profile_path().exists() {
                let p = load_profile();
                c.my_name = p.name.clone();
                c.my_color = rgb(p.color);
                c.my_status = p.status.clone();
                app.set_my_name(p.name.as_str().into());
                app.set_my_initials(initials(&p.name).into());
                app.set_my_color(c.my_color);
                app.set_my_bio(p.bio.as_str().into());
                app.set_my_status(p.status.as_str().into());
            } else {
                // Primeira vez neste PC: o nome de exibição começa igual ao usuário.
                let name = capitalize(&user);
                c.my_name = name.clone();
                let _ = save_profile(&Profile {
                    name: name.clone(),
                    bio: String::new(),
                    status: "online".into(),
                    color: color_hex(c.my_color),
                });
                app.set_my_name(name.as_str().into());
                app.set_my_initials(initials(&name).into());
            }
            c.my_avatar = npc_client::avatars::my_id();
            apply_my_avatar(&app, &c);
            // Cria (ou atualiza) o arquivo de perfil na pasta do app
            if let Some(id) = c.identity.lock().unwrap().as_ref().filter(|i| i.can_export())
                && let Err(e) = profile::profile_file_bytes(id)
            {
                npc_client::errlog::note(format!("Não consegui gravar o arquivo do perfil: {e:#}"));
            }
            let warnings = c.connect_saved();
            apply_my_voice(&app, &c.voice_prefs);
            app.set_logged_in(true);
            app.set_toast(format!("Bem-vindo, @{user}!").into());
            for w in warnings {
                show_error(&app, w);
            }
            redraw(&ui, &c);
        }
    });

    app.on_logout({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            if let Err(e) = Identity::forget(&Identity::default_path()) {
                app.set_toast(format!("{e}").into());
                return;
            }
            app.invoke_leave_voice();
            let mut c = ctx.borrow_mut();
            c.disconnect_all();
            *c.identity.lock().unwrap() = None;
            app.set_dialog(SharedString::new());
            app.set_current_server(-1);
            app.set_page("home".into());
            app.set_my_username(SharedString::new());
            app.set_my_fingerprint(SharedString::new());
            app.set_logged_in(false);
            redraw(&ui, &c);
        }
    });

    app.on_quit(|| {
        let _ = slint::quit_event_loop();
    });

    // Atalho para desenvolvimento: NPC_DEMO="server,voice,profile,light"
    if let Ok(demo_steps) = std::env::var("NPC_DEMO") {
        for step in demo_steps.split(',') {
            match step.trim() {
                "server" => app.invoke_open_server(0),
                "server2" => app.invoke_open_server(1),
                "mic-test" => app.invoke_open_mic_test(),
                "watch" => {
                    // Lucas compartilhando: uma "tela" de exemplo
                    let lucas =
                        ctx.borrow().data.servers[0].members.iter().find(|m| m.display_name == "Lucas").map(|m| m.id);
                    if let Some(id) = lucas {
                        app.invoke_watch_share(id as i32);
                        let (w, h) = (1280u32, 720u32);
                        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
                        for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
                            let (x, y) = (i as u32 % w, i as u32 / w);
                            let bar = y < 40 || x < 220;
                            *px = if bar {
                                slint::Rgba8Pixel { r: 30, g: 32, b: 48, a: 255 }
                            } else if (x / 60 + y / 60) % 2 == 0 {
                                slint::Rgba8Pixel { r: 60, g: 140, b: 90, a: 255 }
                            } else {
                                slint::Rgba8Pixel { r: 70, g: 160, b: 100, a: 255 }
                            };
                        }
                        app.set_share_frame(slint::Image::from_rgba8(buf));
                        app.set_share_has_frame(true);
                        app.set_share_info("1280×720".into());
                        app.set_watching_viewers("você, Bia, Rafa".into());
                    }
                }
                "sharing" => {
                    // Eu compartilhando um jogo, com duas pessoas assistindo
                    let (w, h) = (616u32, 346u32);
                    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
                    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
                        let (x, y) = (i as u32 % w, i as u32 / w);
                        let sky = y < h * 3 / 5;
                        *px = if sky {
                            slint::Rgba8Pixel { r: 40, g: 70 + (y / 4) as u8, b: 150, a: 255 }
                        } else {
                            slint::Rgba8Pixel { r: 50, g: 120 + ((x / 20) % 2 * 20) as u8, b: 60, a: 255 }
                        };
                    }
                    app.set_sharing(true);
                    app.set_my_share_frame(slint::Image::from_rgba8(buf));
                    app.set_my_share_has_frame(true);
                    app.set_my_share_source("Partida ranqueada · jogo".into());
                    app.set_my_share_viewers("Bia, Lucas".into());
                    let parts = app.get_participants();
                    if let Some(mut me) = parts.row_data(0) {
                        me.sharing = true;
                        me.viewers = "Bia, Lucas".into();
                        me.viewer_count = 2;
                        parts.set_row_data(0, me);
                    }
                }
                "error" => show_error(
                    &app,
                    "Os Brabos: O host (203.0.113.7:7777) não respondeu. Ele está ligado? A porta está liberada? \
                     Pela internet, o roteador do host precisa abrir a porta (UPnP) ou vocês usam o Tailscale.",
                ),
                "muted" => app.invoke_toggle_mute(),
                "chat" => app.invoke_open_channel(app.get_current_channel()),
                "share" => app.invoke_toggle_share(),
                "voice" => {
                    let voice =
                        ctx.borrow().data.servers.first().and_then(|s| {
                            s.channels.iter().find(|c| c.kind == ChannelKind::Voice).map(|c| c.id as i32)
                        });
                    if let Some(v) = voice {
                        app.invoke_join_voice(v);
                    }
                }
                "profile" => app.invoke_open_profile(),
                // Imagem de exemplo no chat (degradê gerado aqui, sem arquivo)
                "image" => {
                    let img = image::RgbImage::from_fn(960, 540, |x, y| {
                        image::Rgb([(x * 255 / 960) as u8, (y * 255 / 540) as u8, 180])
                    });
                    let mut png = std::io::Cursor::new(Vec::new());
                    let _ = image::DynamicImage::ImageRgb8(img).write_to(&mut png, image::ImageFormat::Png);
                    if let Ok(p) = npc_client::images::prepare(png.get_ref()) {
                        ctx.borrow_mut().attachment = Some(p);
                        app.invoke_send_message("print da partida de ontem".into());
                    }
                }
                "attach" => {
                    let img = image::RgbImage::from_fn(400, 300, |x, _| image::Rgb([90, (x * 255 / 400) as u8, 200]));
                    let mut png = std::io::Cursor::new(Vec::new());
                    let _ = image::DynamicImage::ImageRgb8(img).write_to(&mut png, image::ImageFormat::Png);
                    if let Ok(p) = npc_client::images::prepare(png.get_ref()) {
                        set_attachment(&app, Some(&p));
                        ctx.borrow_mut().attachment = Some(p);
                    }
                }
                "mention" => app.invoke_composer_edited("chama o @".into()),
                "minimize" => app.set_call_minimized(true),
                "settings" => app.invoke_open_settings(),
                t if t.starts_with("tab-") => app.set_settings_tab(t[4..].into()),
                "home" => app.invoke_go_home(),
                "login" => app.set_logged_in(false),
                "no-backup" => app.set_my_backed_up(false),
                "backup-reminder" => app.set_dialog("backup-reminder".into()),
                "logout" => app.set_dialog("logout".into()),
                "join" => app.set_dialog("join".into()),
                "create" => app.set_dialog("create".into()),
                "invite" => app.invoke_open_invite(),
                "edit" => {
                    // Edita a última mensagem minha do canal aberto
                    let msgs = app.get_messages();
                    if let Some(m) = (0..msgs.row_count()).rev().filter_map(|i| msgs.row_data(i)).find(|m| m.can_edit) {
                        app.set_editing_id(m.id);
                    }
                }
                "offline" => {
                    let mut c = ctx.borrow_mut();
                    if let Some(s) = c.data.servers.first_mut() {
                        s.apply(NetEvent::Disconnected("o host não respondeu".into()));
                    }
                    redraw(&ui, &c);
                }
                "light" => ui.global::<Theme>().set_mode(2),
                "dark" => ui.global::<Theme>().set_mode(1),
                _ => {}
            }
        }
    }

    if let Some((path, window)) = snapshot {
        ui.show()?;
        snapshot::render_to_file(&window, &path).expect("falha ao salvar snapshot");
        return Ok(());
    }

    // Salva o cache de tempos em tempos (e ao fechar)
    let cache_timer = Timer::default();
    cache_timer.start(TimerMode::Repeated, std::time::Duration::from_secs(30), {
        let ctx = ctx.clone();
        move || ctx.borrow_mut().save_caches(true)
    });

    // Erros de outras threads (microfone, captura...) e a fila de avisos
    let error_timer = Timer::default();
    error_timer.start(TimerMode::Repeated, std::time::Duration::from_millis(500), {
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                pump_errors(&ui.global::<AppState>());
            }
        }
    });

    ui.run()?;
    // Janela fechada: salva tudo e desliga os servidores deste PC com calma
    ctx.borrow_mut().disconnect_all();
    Ok(())
}
