//! Compartilhar a tela e assistir a dos outros (só dentro de uma call).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use npc_client::screen::{self, ShareState, Sharer, Source, Viewer};
use npc_common::protocol::ClientMsg;
use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use crate::ui_models::model;
use crate::{AppState, AppWindow, Ctx, ShareSource, show_error};

/// Assistindo e nenhuma imagem chegou depois disto: avisa (com o que pode ser).
const NO_PICTURE_WARNING: Duration = Duration::from_secs(8);

/// Para de compartilhar (e avisa o host, se já tinha avisado).
pub fn stop_share(c: &mut Ctx, app: &AppState) {
    if c.sharer.take().is_some()
        && c.share_announced
        && let Some(s) = c.voice_server_index(app).and_then(|i| c.data.servers.get_mut(i))
    {
        s.send(ClientMsg::StopShare);
    }
    c.share_announced = false;
    app.set_sharing(false);
    app.set_my_share_has_frame(false);
    app.set_my_share_source(SharedString::new());
}

/// Para de assistir.
pub fn stop_watching(c: &mut Ctx, app: &AppState) {
    if c.viewer.take().is_some()
        && let Some(s) = c.voice_server_index(app).and_then(|i| c.data.servers.get_mut(i))
    {
        s.send(ClientMsg::WatchShare { user_id: None });
        if let Some(l) = &s.voice_link {
            *l.video_sink.lock().unwrap() = None;
        }
    }
    app.set_watching(-1);
    app.set_share_has_frame(false);
}

/// Depois de uma mudança na call: quem eu assisto ainda está compartilhando?
pub fn check_watching(c: &mut Ctx, app: &AppState) {
    let Some(author) = c.viewer.as_ref().map(|v| v.author) else { return };
    let vc = app.get_voice_channel() as i64;
    let still = c
        .voice_server_index(app)
        .and_then(|i| c.data.servers.get(i))
        .is_some_and(|s| s.voice.iter().any(|m| m.user_id == author && m.channel_id == vc && m.sharing));
    if !still {
        let name = app.get_watching_name();
        stop_watching(c, app);
        app.set_toast(format!("{name} parou de compartilhar a tela").into());
    }
}

/// Abre a janela de escolha e carrega telas e janelas (com miniatura) em segundo plano.
fn open_picker(ui: &AppWindow) {
    let app = ui.global::<AppState>();
    app.set_share_sources(model(vec![]));
    app.set_share_sources_loading(true);
    app.set_dialog("share-picker".into());
    if app.get_demo() {
        show_sources(ui, demo_sources());
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let list = screen::list_sources();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                show_sources(&ui, list);
            }
        });
    });
}

fn show_sources(ui: &AppWindow, list: Vec<screen::SourceInfo>) {
    let app = ui.global::<AppState>();
    let items: Vec<ShareSource> = list
        .iter()
        .map(|s| {
            let (thumb, has_thumb) = match &s.thumb {
                Some((w, h, rgba)) => {
                    (slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(rgba, *w, *h)), true)
                }
                None => (slint::Image::default(), false),
            };
            ShareSource {
                name: s.name.as_str().into(),
                window: matches!(s.source, Source::Window(_)),
                thumb,
                has_thumb,
            }
        })
        .collect();
    SOURCES.with(|v| *v.borrow_mut() = list.iter().map(|s| (s.source, s.name.clone())).collect());
    app.set_share_sources(model(items));
    app.set_share_sources_loading(false);
}

/// Exemplos para o modo demonstração.
fn demo_sources() -> Vec<screen::SourceInfo> {
    let fake = |r: u8, g: u8, b: u8| {
        let (w, h) = (320u32, 180u32);
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let top = y < 16;
                px.extend_from_slice(&if top {
                    [30, 32, 48, 255]
                } else {
                    [r, g.saturating_add((x / 8) as u8), b, 255]
                });
            }
        }
        Some((w, h, px))
    };
    vec![
        screen::SourceInfo { source: Source::Monitor(1), name: "Tela inteira".into(), thumb: fake(40, 60, 120) },
        screen::SourceInfo {
            source: Source::Window(2),
            name: "Partida ranqueada · jogo".into(),
            thumb: fake(60, 120, 70),
        },
        screen::SourceInfo {
            source: Source::Window(3),
            name: "Planilha do campeonato · navegador".into(),
            thumb: fake(200, 200, 210),
        },
    ]
}

thread_local! {
    /// Fontes mostradas na janela de escolha (mesma ordem da lista da interface).
    static SOURCES: RefCell<Vec<(Source, String)>> = const { RefCell::new(Vec::new()) };
}

/// Começa a compartilhar. O host só fica sabendo quando a imagem começar a sair.
fn begin(ui: &AppWindow, ctx: &Rc<RefCell<Ctx>>, timer: &Rc<Timer>, source: Option<(Source, String)>) {
    let app = ui.global::<AppState>();
    let mut c = ctx.borrow_mut();
    let Some(link) = c.voice_server_index(&app).and_then(|i| c.data.servers[i].voice_link.clone()) else {
        app.set_toast("Entre numa call para compartilhar a tela".into());
        return;
    };
    let (source, name) = match source {
        Some((s, n)) => (Some(s), n),
        None => (None, String::new()), // Wayland: quem escolhe é a janela do sistema
    };
    c.sharer = Some(Sharer::start(link.video_out.clone(), link.need_key.clone(), source));
    c.share_announced = false;
    app.set_sharing(true);
    app.set_my_share_has_frame(false);
    app.set_my_share_source(name.into());
    drop(c);

    let (ui, ctx) = (ui.as_weak(), ctx.clone());
    timer.start(TimerMode::Repeated, Duration::from_millis(300), move || {
        let Some(ui) = ui.upgrade() else { return };
        let app = ui.global::<AppState>();
        let Ok(mut c) = ctx.try_borrow_mut() else { return };
        let Some(state) = c.sharer.as_ref().map(|s| s.state()) else { return };
        // A prévia da minha tela e avisos da captura
        if let Some(sh) = &c.sharer {
            let mut p = sh.preview.lock().unwrap();
            if p.fresh && p.rgba.len() >= (p.w * p.h * 4) as usize {
                p.fresh = false;
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&p.rgba, p.w, p.h);
                app.set_my_share_frame(slint::Image::from_rgba8(buf));
                app.set_my_share_has_frame(true);
            }
            drop(p);
            if let Some(w) = sh.take_warning() {
                show_error(&app, format!("Compartilhamento de tela: {w}"));
            }
        }
        match state {
            ShareState::Choosing => {}
            ShareState::Live if !c.share_announced => {
                if let Some(s) = c.voice_server_index(&app).and_then(|i| c.data.servers.get_mut(i)) {
                    s.send(ClientMsg::StartShare);
                }
                c.share_announced = true;
                app.set_toast("Compartilhando a sua tela".into());
            }
            ShareState::Live => {}
            ShareState::Ended(why) => {
                stop_share(&mut c, &app);
                if let Some(why) = why {
                    show_error(&app, format!("O compartilhamento de tela parou: {why}"));
                }
            }
        }
    });
}

pub fn install(ui: &AppWindow, ctx: &Rc<RefCell<Ctx>>) {
    let app = ui.global::<AppState>();
    let share_timer = Rc::new(Timer::default());
    let frame_timer = Rc::new(Timer::default());

    app.on_toggle_share({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), share_timer.clone());
        move || {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let mut c = ctx.borrow_mut();
            if c.sharer.is_some() || (c.demo && app.get_sharing()) {
                stop_share(&mut c, &app);
                app.set_toast("Você parou de compartilhar a tela".into());
                return;
            }
            if !c.demo && c.voice_server_index(&app).and_then(|i| c.data.servers[i].voice_link.as_ref()).is_none() {
                app.set_toast("Entre numa call para compartilhar a tela".into());
                return;
            }
            if c.demo || screen::needs_picker() {
                // Windows/X11: a nossa janela de escolha (no Wayland é a do sistema)
                drop(c);
                open_picker(&ui_s);
            } else {
                drop(c);
                begin(&ui_s, &ctx, &timer, None);
            }
        }
    });

    app.on_pick_share_source({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), share_timer.clone());
        move |i| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            app.set_dialog(SharedString::new());
            let source = SOURCES.with(|v| v.borrow().get(i as usize).cloned());
            if ctx.borrow().demo {
                app.set_sharing(true);
                app.set_my_share_source(source.map(|s| s.1).unwrap_or_default().into());
                return;
            }
            if let Some(src) = source {
                begin(&ui, &ctx, &timer, Some(src));
            }
        }
    });

    app.on_watch_share({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), frame_timer.clone());
        move |id| {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            stop_watching(&mut c, &app);
            let Some(idx) = c.voice_server_index(&app) else { return };
            let name = c.data.servers[idx].member(id as i64).map(|u| u.display_name.clone()).unwrap_or_default();
            app.set_watching_name(name.into());
            app.set_share_info(SharedString::new());
            app.set_watching(id);
            app.set_screen_minimized(false);
            app.set_call_minimized(true); // a tela ocupa o lugar do chat; a call fica no cantinho
            if c.demo {
                return;
            }
            let viewer = match Viewer::new(id as i64) {
                Ok(v) => v,
                Err(e) => {
                    show_error(&app, format!("Não consegui abrir o vídeo: {e:#}"));
                    app.set_watching(-1);
                    return;
                }
            };
            let s = &mut c.data.servers[idx];
            if let Some(l) = &s.voice_link {
                *l.video_sink.lock().unwrap() = Some(viewer.incoming());
            }
            s.send(ClientMsg::WatchShare { user_id: Some(id as i64) });
            c.viewer = Some(viewer);
            drop(c);

            // Mostra o quadro mais novo (até ~30 por segundo)
            let (ui, ctx) = (ui.as_weak(), ctx.clone());
            let (since, got_one, warned) = (Instant::now(), Cell::new(false), Cell::new(false));
            timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
                let Some(ui) = ui.upgrade() else { return };
                let Ok(c) = ctx.try_borrow() else { return };
                let Some(v) = &c.viewer else { return };
                let mut p = v.picture.lock().unwrap();
                if !p.fresh || p.rgba.len() < (p.w * p.h * 4) as usize {
                    if !got_one.get() && !warned.get() && since.elapsed() > NO_PICTURE_WARNING {
                        warned.set(true);
                        let app = ui.global::<AppState>();
                        show_error(
                            &app,
                            format!(
                                "Nenhuma imagem chegou da tela de {} em {} s. A captura do outro lado pode \
                                 ter falhado (jogo em tela cheia?) ou a conexão está lenta.",
                                app.get_watching_name(),
                                NO_PICTURE_WARNING.as_secs()
                            ),
                        );
                    }
                    return;
                }
                got_one.set(true);
                p.fresh = false;
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&p.rgba, p.w, p.h);
                let app = ui.global::<AppState>();
                app.set_share_frame(slint::Image::from_rgba8(buf));
                app.set_share_has_frame(true);
                app.set_share_info(format!("{}×{}", p.w, p.h).into());
            });
        }
    });

    app.on_stop_watching({
        let (ui, ctx, timer) = (ui.as_weak(), ctx.clone(), frame_timer.clone());
        move || {
            timer.stop();
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            stop_watching(&mut ctx.borrow_mut(), &app);
            app.set_call_minimized(false);
        }
    });
}
