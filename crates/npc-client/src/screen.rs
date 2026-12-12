//! Compartilhamento de tela: captura (xcap), H.264 (OpenH264) e decodificação para quem assiste.
//!
//! Custo (medido num PC de 2024; num PC fraco conte 2 a 3 vezes mais):
//! - quem compartilha: reduzir + converter cor ~3 ms e codificar ~4 ms por quadro em 720p,
//!   a 15 quadros/s ≈ 10% de um núcleo; ~1,5 Mbps de envio;
//! - quem assiste: decodificar ~2-4 ms por quadro em 720p ≈ 5% de um núcleo por tela;
//! - host: não decodifica, só repassa: ~1,5 Mbps de envio por espectador de cada tela.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use npc_common::protocol::video_packet;
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, UsageType};
use openh264::formats::{YUVSlices, YUVSource};

/// Qualidade fixa: leve o bastante para PC fraco e boa para ler texto.
pub const MAX_W: u32 = 1280;
pub const MAX_H: u32 = 720;
pub const FPS: u32 = 15;
const BITRATE: u32 = 1_500_000;
/// Um quadro completo a cada 4 s: quem perdeu algo se recupera sozinho.
const KEY_EVERY: Duration = Duration::from_secs(4);

/// Tamanho de saída: cabe em `MAX_W`×`MAX_H` mantendo a proporção, sem aumentar, par.
pub fn fit(w: u32, h: u32) -> (u32, u32) {
    let s = (MAX_W as f32 / w as f32).min(MAX_H as f32 / h as f32).min(1.0);
    let even = |v: f32| ((v as u32) & !1).max(2);
    (even(w as f32 * s), even(h as f32 * s))
}

/// Imagem I420 (Y cheio, U e V com metade da largura e da altura).
pub struct I420 {
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420 {
    pub fn new(w: usize, h: usize) -> Self {
        Self { w, h, y: vec![0; w * h], u: vec![128; w * h / 4], v: vec![128; w * h / 4] }
    }

    /// RGB de um ponto (BT.601 "limitado", o inverso de `rgba_to_i420`).
    fn rgb_at(&self, x: usize, y: usize) -> [u8; 3] {
        let c = self.y[y * self.w + x] as i32 - 16;
        let i = (y / 2) * (self.w / 2) + x / 2;
        let (d, e) = (self.u[i] as i32 - 128, self.v[i] as i32 - 128);
        let px = |v: i32| (v >> 8).clamp(0, 255) as u8;
        [px(298 * c + 409 * e + 128), px(298 * c - 100 * d - 208 * e + 128), px(298 * c + 516 * d + 128)]
    }
}

/// Um quadro da captura: RGBA em tamanho cheio (Linux e a captura WGC) ou já reduzido e em
/// I420 (captura DXGI do Windows, que reduz e converte na placa de vídeo).
pub enum CapFrame {
    Rgba(xcap::Frame),
    Yuv(I420),
}

impl CapFrame {
    fn valid(&self) -> bool {
        match self {
            CapFrame::Rgba(f) => f.width > 0 && f.height > 0 && f.raw.len() >= (f.width * f.height * 4) as usize,
            CapFrame::Yuv(i) => i.w > 0 && i.h > 0 && i.y.len() >= i.w * i.h,
        }
    }
}

/// Reduz um RGBA para `out.w`×`out.h` e converte para I420 numa passada só
/// (ponto mais próximo; inteiros, BT.601 "limitado", o que o H.264 espera).
pub fn rgba_to_i420(rgba: &[u8], sw: usize, sh: usize, out: &mut I420) {
    let (w, h) = (out.w, out.h);
    let xs: Vec<usize> = (0..w).map(|x| (x * sw / w).min(sw - 1) * 4).collect();
    for oy in 0..h {
        let row = &rgba[(oy * sh / h).min(sh - 1) * sw * 4..];
        let yrow = &mut out.y[oy * w..(oy + 1) * w];
        for (ox, &sx) in xs.iter().enumerate() {
            let (r, g, b) = (row[sx] as i32, row[sx + 1] as i32, row[sx + 2] as i32);
            yrow[ox] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
        }
        if oy % 2 == 0 {
            let cw = w / 2;
            let base = (oy / 2) * cw;
            for cx in 0..cw {
                let sx = xs[cx * 2];
                let (r, g, b) = (row[sx] as i32, row[sx + 1] as i32, row[sx + 2] as i32);
                out.u[base + cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                out.v[base + cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
    }
}

fn encoder() -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        // Não existem no modo "conteúdo de tela" (só evitam um aviso no terminal)
        .adaptive_quantization(false)
        .background_detection(false)
        .bitrate(BitRate::from_bps(BITRATE))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .skip_frames(true);
    Ok(Encoder::with_api_config(OpenH264API::from_source(), cfg)?)
}

/// Codifica quadros RGBA de qualquer tamanho; devolve `(é completo, h264)`.
pub struct FrameEncoder {
    enc: Encoder,
    buf: Option<I420>,
    last_key: Option<Instant>,
}

impl FrameEncoder {
    pub fn new() -> Result<Self> {
        Ok(Self { enc: encoder()?, buf: None, last_key: None })
    }

    pub fn encode(&mut self, rgba: &[u8], w: u32, h: u32, force_key: bool) -> Result<Option<(bool, Vec<u8>)>> {
        let (ow, oh) = fit(w, h);
        self.prepare(ow as usize, oh as usize)?;
        let buf = self.buf.as_mut().expect("acabei de criar");
        rgba_to_i420(rgba, w as usize, h as usize, buf);
        let yuv = YUVSlices::new((&buf.y, &buf.u, &buf.v), (buf.w, buf.h), (buf.w, buf.w / 2, buf.w / 2));
        encode_yuv(&mut self.enc, &mut self.last_key, &yuv, force_key)
    }

    /// Quadro que já veio reduzido e em I420 (da placa de vídeo): vai direto para o codificador.
    pub fn encode_i420(&mut self, img: &I420, force_key: bool) -> Result<Option<(bool, Vec<u8>)>> {
        self.prepare(img.w, img.h)?;
        let yuv = YUVSlices::new((&img.y, &img.u, &img.v), (img.w, img.h), (img.w, img.w / 2, img.w / 2));
        encode_yuv(&mut self.enc, &mut self.last_key, &yuv, force_key)
    }

    /// A tela mudou de tamanho (ex.: trocou de janela): recomeça o codificador.
    fn prepare(&mut self, w: usize, h: usize) -> Result<()> {
        if self.buf.as_ref().is_none_or(|b| (b.w, b.h) != (w, h)) {
            self.enc = encoder()?;
            self.buf = Some(I420::new(w, h));
            self.last_key = None;
        }
        Ok(())
    }
}

fn encode_yuv(
    enc: &mut Encoder,
    last_key: &mut Option<Instant>,
    yuv: &impl YUVSource,
    force_key: bool,
) -> Result<Option<(bool, Vec<u8>)>> {
    if force_key || last_key.is_none_or(|t| t.elapsed() >= KEY_EVERY) {
        enc.force_intra_frame();
    }
    let bs = enc.encode(yuv)?;
    if matches!(bs.frame_type(), FrameType::Skip | FrameType::Invalid) {
        return Ok(None);
    }
    let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
    if key {
        *last_key = Some(Instant::now());
    }
    Ok(Some((key, bs.to_vec())))
}

/// Situação do compartilhamento, para a interface.
#[derive(Debug, Clone, PartialEq)]
pub enum ShareState {
    /// Esperando o usuário escolher a tela (janela do sistema).
    Choosing,
    Live,
    /// Acabou (cancelou na janela do sistema, ou erro).
    Ended(Option<String>),
}

/// Compartilhando a tela: uma thread captura e codifica; os quadros saem por `out`.
pub struct Sharer {
    stop: Arc<AtomicBool>,
    need_key: Arc<AtomicBool>,
    state: Arc<Mutex<ShareState>>,
    /// O que está indo, pequeno (para eu ver o que estou compartilhando).
    pub preview: Arc<Mutex<Picture>>,
    warning: Arc<Mutex<Option<String>>>,
}

/// Sem imagem nenhuma da captura depois disto: algo está errado (avisa a pessoa).
const NO_IMAGE_WARNING: Duration = Duration::from_secs(5);
/// Tela parada: reenvia o último quadro neste ritmo (quem começa a assistir vê na hora).
const IDLE_RESEND: Duration = Duration::from_secs(1);
/// Lado maior da prévia (2× os 308 px da janelinha, para telas de alta resolução).
const PREVIEW_MAX: u32 = 616;
const PREVIEW_EVERY: Duration = Duration::from_millis(250);

impl Sharer {
    /// Abre a escolha de tela do sistema (no Wayland, a janela do KDE/GNOME) e começa.
    /// `out` recebe pacotes prontos (`video_packet::client`); `need_key` vem da rede
    /// (fila cheia) e de quem começou a assistir.
    /// `source` = o que o usuário escolheu na janela do NPC (`None` = a janela do sistema decide,
    /// como no Wayland).
    pub fn start(out: tokio::sync::mpsc::Sender<Vec<u8>>, need_key: Arc<AtomicBool>, source: Option<Source>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ShareState::Choosing));
        let preview = Arc::new(Mutex::new(Picture::default()));
        let warning = Arc::new(Mutex::new(None));
        let ctx = Loop {
            stop: stop.clone(),
            need_key: need_key.clone(),
            state: state.clone(),
            preview: preview.clone(),
            warning: warning.clone(),
        };
        std::thread::Builder::new()
            .name("npc-tela".into())
            .spawn(move || {
                let end = match capture_loop(&out, &ctx, source) {
                    Ok(()) => None,
                    Err(e) => Some(format!("{e:#}")),
                };
                *ctx.state.lock().unwrap() = ShareState::Ended(end);
            })
            .expect("thread da tela");
        Self { stop, need_key, state, preview, warning }
    }

    pub fn state(&self) -> ShareState {
        self.state.lock().unwrap().clone()
    }

    /// Alguém começou a assistir: o próximo quadro sai completo.
    pub fn request_key(&self) {
        self.need_key.store(true, Ordering::Relaxed);
    }

    /// Aviso novo para mostrar (ex.: a captura não manda imagem).
    pub fn take_warning(&self) -> Option<String> {
        self.warning.lock().unwrap().take()
    }
}

impl Drop for Sharer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Loop {
    stop: Arc<AtomicBool>,
    need_key: Arc<AtomicBool>,
    state: Arc<Mutex<ShareState>>,
    preview: Arc<Mutex<Picture>>,
    warning: Arc<Mutex<Option<String>>>,
}

fn capture_loop(out: &tokio::sync::mpsc::Sender<Vec<u8>>, l: &Loop, source: Option<Source>) -> Result<()> {
    // No Wayland isto abre a janela do sistema para escolher a tela ou a janela
    let capture = Capture::open(source)?;
    let frames = &capture.frames;
    *l.state.lock().unwrap() = ShareState::Live;

    let mut enc = FrameEncoder::new()?;
    let interval = Duration::from_secs(1) / FPS;
    let started = Instant::now();
    let mut next = Instant::now();
    let mut last: Option<CapFrame> = None;
    let mut last_sent = Instant::now();
    let mut last_preview: Option<Instant> = None;
    let mut warned = false;
    let result = loop {
        if l.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        // A captura pode vir a 60 quadros/s: pega o mais novo e descarta o resto
        let fresh = match frames.recv_timeout(Duration::from_millis(200)) {
            Ok(mut f) => {
                while let Ok(newer) = frames.try_recv() {
                    f = newer;
                }
                f.valid().then_some(f)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(anyhow!("a captura da tela parou")),
        };
        if last.is_none() && fresh.is_none() && !warned && started.elapsed() > NO_IMAGE_WARNING {
            warned = true;
            *l.warning.lock().unwrap() = Some(
                "a captura não está mandando imagem. Se for um jogo em tela cheia, \
                 tente o modo \"janela sem bordas\" nas opções de vídeo do jogo."
                    .into(),
            );
        }
        let now = Instant::now();
        let frame = match fresh {
            Some(f) => {
                if now < next {
                    last = Some(f);
                    continue;
                }
                last.insert(f)
            }
            // Tela parada (a captura só manda quando algo muda): de vez em quando, ou quando
            // alguém começa a assistir, manda o último quadro de novo
            None => match last.as_ref() {
                Some(f) if l.need_key.load(Ordering::Relaxed) || last_sent.elapsed() >= IDLE_RESEND => f,
                _ => continue,
            },
        };
        next = (next + interval).max(now);
        if last_preview.is_none_or(|t| t.elapsed() >= PREVIEW_EVERY) {
            last_preview = Some(now);
            update_preview(&l.preview, frame);
        }
        let force = l.need_key.swap(false, Ordering::Relaxed);
        let encoded = match frame {
            CapFrame::Rgba(f) => enc.encode(&f.raw, f.width, f.height, force)?,
            CapFrame::Yuv(img) => enc.encode_i420(img, force)?,
        };
        if let Some((key, h264)) = encoded {
            last_sent = Instant::now();
            match out.try_send(video_packet::client(key, &h264)) {
                Ok(()) => {}
                // Rede atrasada: este quadro se perde, o próximo vai completo
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => l.need_key.store(true, Ordering::Relaxed),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break Ok(()),
            }
        }
    };
    drop(capture);
    result
}

/// Reduz o quadro para a prévia (ponto mais próximo: é só para reconhecer o que está indo).
fn update_preview(preview: &Mutex<Picture>, frame: &CapFrame) {
    let (w, h) = match frame {
        CapFrame::Rgba(f) => (f.width.max(1), f.height.max(1)),
        CapFrame::Yuv(i) => (i.w.max(1) as u32, i.h.max(1) as u32),
    };
    let s = (PREVIEW_MAX as f32 / w.max(h) as f32).min(1.0);
    let (pw, ph) = (((w as f32 * s) as u32).max(1), ((h as f32 * s) as u32).max(1));
    let mut rgba = Vec::with_capacity((pw * ph * 4) as usize);
    for y in 0..ph {
        let sy = (y * h / ph) as usize;
        for x in 0..pw {
            let sx = (x * w / pw) as usize;
            let [r, g, b] = match frame {
                CapFrame::Rgba(f) => {
                    let i = (sy * w as usize + sx) * 4;
                    [f.raw[i], f.raw[i + 1], f.raw[i + 2]]
                }
                CapFrame::Yuv(img) => img.rgb_at(sx, sy),
            };
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    let mut p = preview.lock().unwrap();
    p.w = pw;
    p.h = ph;
    p.rgba = rgba;
    p.fresh = true;
}

/// O que compartilhar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Monitor(u32),
    Window(u32),
}

/// Uma opção na janela de escolha: nome e miniatura (RGBA).
pub struct SourceInfo {
    pub source: Source,
    pub name: String,
    pub thumb: Option<(u32, u32, Vec<u8>)>,
}

/// Wayland: quem escolhe é a janela do sistema (portal). Nos outros, o NPC mostra a dele.
pub fn needs_picker() -> bool {
    if cfg!(target_os = "windows") {
        return true;
    }
    std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var("XDG_SESSION_TYPE").map(|t| t != "wayland").unwrap_or(true)
}

/// Lado maior das miniaturas.
const THUMB: u32 = 320;

fn thumb(img: xcap::image::RgbaImage) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let s = (THUMB as f32 / w.max(h) as f32).min(1.0);
    let (tw, th) = (((w as f32 * s) as u32).max(1), ((h as f32 * s) as u32).max(1));
    let raw = img.into_raw();
    let mut out = Vec::with_capacity((tw * th * 4) as usize);
    for y in 0..th {
        let row = ((y * h / th) * w) as usize;
        for x in 0..tw {
            let i = (row + (x * w / tw) as usize) * 4;
            out.extend_from_slice(&raw[i..i + 4]);
        }
    }
    Some((tw, th, out))
}

/// Telas e janelas abertas, com miniatura (demora um pouco: rodar fora da interface).
pub fn list_sources() -> Vec<SourceInfo> {
    let mut out = vec![];
    if let Ok(monitors) = xcap::Monitor::all() {
        let many = monitors.len() > 1;
        for (i, m) in monitors.iter().enumerate() {
            let Ok(id) = m.id() else { continue };
            let name = match (many, m.is_primary().unwrap_or(false)) {
                (false, _) => "Tela inteira".to_string(),
                (true, true) => format!("Tela {} (principal)", i + 1),
                (true, false) => format!("Tela {}", i + 1),
            };
            out.push(SourceInfo { source: Source::Monitor(id), name, thumb: m.capture_image().ok().and_then(thumb) });
        }
    }
    let windows = match xcap::Window::all() {
        Ok(w) => w,
        Err(e) => {
            crate::errlog::note(format!("Escolha de tela: não consegui listar as janelas: {e}"));
            return out;
        }
    };
    let me = std::process::id();
    let total = windows.len();
    let mut skipped: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut query_errors = 0usize;
    for w in windows {
        let info = WindowInfo {
            id: w.id().ok(),
            // Se o Windows não responder (janela de administrador, de outro usuário...),
            // mostra a janela mesmo assim em vez de esconder: antes, um erro aqui sumia com todas.
            minimized: w.is_minimized().inspect_err(|_| query_errors += 1).unwrap_or(false),
            mine: w.pid().ok() == Some(me),
            size: match (w.width(), w.height()) {
                (Ok(width), Ok(height)) => Some((width, height)),
                _ => {
                    query_errors += 1;
                    None
                }
            },
            title: w.title().unwrap_or_default(),
        };
        if let Err(why) = info.check() {
            *skipped.entry(why).or_default() += 1;
            continue;
        }
        let Some(id) = info.id else { continue };
        let app = w.app_name().unwrap_or_default();
        let title = info.title;
        let name = if app.is_empty() || title.contains(&app) { title } else { format!("{title} · {app}") };
        out.push(SourceInfo { source: Source::Window(id), name, thumb: w.capture_image().ok().and_then(thumb) });
    }
    let shown = out.iter().filter(|s| matches!(s.source, Source::Window(_))).count();
    crate::errlog::note(format!(
        "Escolha de tela: {total} janelas encontradas, {shown} mostradas, descartadas {skipped:?}, \
         {query_errors} consultas com erro"
    ));
    out
}

/// O que a escolha de tela precisa saber de uma janela (separado para dar para testar).
struct WindowInfo {
    id: Option<u32>,
    minimized: bool,
    mine: bool,
    /// `None` = o Windows não informou.
    size: Option<(u32, u32)>,
    title: String,
}

impl WindowInfo {
    /// `Err(motivo)` = não aparece na lista.
    fn check(&self) -> std::result::Result<(), &'static str> {
        if self.id.is_none() {
            return Err("sem id");
        }
        if self.mine {
            return Err("do próprio NPC");
        }
        if self.minimized {
            return Err("minimizada");
        }
        if self.title.trim().is_empty() {
            return Err("sem título");
        }
        if self.size.is_some_and(|(w, h)| w < 120 || h < 80) {
            return Err("pequena demais");
        }
        Ok(())
    }
}

/// Uma captura em andamento; para ao ser largada.
struct Capture {
    frames: mpsc::Receiver<CapFrame>,
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl Capture {
    #[cfg(target_os = "windows")]
    fn open(source: Option<Source>) -> Result<Self> {
        let source = match source {
            Some(s) => s,
            None => Source::Monitor(primary(&xcap::Monitor::all().map_err(|e| anyhow!("{e}"))?)?.id()?),
        };
        // DXGI: sem borda amarela e leve para o jogo (P14/P15). Se não abrir neste PC
        // (ex.: notebook com duas placas de vídeo), a WGC fica de plano B.
        match dxgi::open(source) {
            Ok(c) => Ok(c),
            Err(e) => {
                crate::errlog::note(format!("captura DXGI indisponível ({e:#}); usando a do Windows (WGC)"));
                wgc::open(source)
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn open(source: Option<Source>) -> Result<Self> {
        match source {
            Some(Source::Window(id)) => Self::window(id),
            Some(Source::Monitor(id)) => Self::recorder(Some(id)),
            // Wayland: a janela do sistema escolhe
            None => Self::recorder(None),
        }
    }

    /// Janela: tira "fotos" dela no ritmo do vídeo (funciona mesmo com outra janela na frente).
    #[cfg(not(target_os = "windows"))]
    fn window(id: u32) -> Result<Self> {
        let find = move || -> Result<xcap::Window> {
            xcap::Window::all()
                .map_err(|e| anyhow!("{e}"))?
                .into_iter()
                .find(|w| w.id().ok() == Some(id))
                .ok_or_else(|| anyhow!("a janela foi fechada"))
        };
        find()?; // confere já, para o erro aparecer na hora
        let (tx, frames) = mpsc::sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::Builder::new().name("npc-janela".into()).spawn(move || {
            let Ok(win) = find() else { return };
            let interval = Duration::from_secs(1) / FPS;
            while !stop2.load(Ordering::Relaxed) {
                let t = Instant::now();
                match win.capture_image() {
                    Ok(img) => {
                        let (w, h) = img.dimensions();
                        if matches!(
                            tx.try_send(CapFrame::Rgba(xcap::Frame::new(w, h, img.into_raw()))),
                            Err(mpsc::TrySendError::Disconnected(_))
                        ) {
                            return;
                        }
                    }
                    // Fechou a janela: acaba (quem lê vê o canal fechar)
                    Err(_) if find().is_err() => return,
                    Err(_) => {}
                }
                std::thread::sleep(interval.saturating_sub(t.elapsed()));
            }
        })?;
        Ok(Self { frames, stop: Some(Box::new(move || stop.store(true, Ordering::Relaxed))) })
    }

    /// Linux (X11 ou Wayland pelo portal): o gravador da `xcap`.
    #[cfg(not(target_os = "windows"))]
    fn recorder(id: Option<u32>) -> Result<Self> {
        use anyhow::Context as _;
        let monitors = xcap::Monitor::all().map_err(|e| anyhow!("{e}"))?;
        let monitor = match id {
            Some(id) => {
                monitors.iter().find(|m| m.id().ok() == Some(id)).ok_or_else(|| anyhow!("tela não encontrada"))?
            }
            None => primary(&monitors)?,
        };
        // No Wayland isto abre a janela do sistema
        let (recorder, raw) =
            monitor.video_recorder().map_err(|e| anyhow!("{e}")).context("o compartilhamento foi cancelado")?;
        recorder.start().map_err(|e| anyhow!("{e}"))?;
        // Repassa os quadros da xcap como `CapFrame` (acaba quando um dos lados fecha)
        let (tx, frames) = mpsc::sync_channel(2);
        std::thread::Builder::new().name("npc-gravador".into()).spawn(move || {
            while let Ok(f) = raw.recv() {
                if matches!(tx.try_send(CapFrame::Rgba(f)), Err(mpsc::TrySendError::Disconnected(_))) {
                    return;
                }
            }
        })?;
        Ok(Self {
            frames,
            stop: Some(Box::new(move || {
                let _ = recorder.stop();
            })),
        })
    }
}

fn primary(monitors: &[xcap::Monitor]) -> Result<&xcap::Monitor> {
    monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or(monitors.first())
        .ok_or_else(|| anyhow!("nenhuma tela encontrada"))
}

/// Windows: captura pelo DXGI Desktop Duplication (o mesmo caminho do Discord para "tela inteira"),
/// feita aqui em vez da `xcap`, para resolver os problemas de antes:
///
/// - **sem borda amarela** em nenhum Windows (P15);
/// - **leve para o jogo** (P14): no máximo `FPS` quadros por segundo; a imagem é reduzida para
///   720p e convertida para o formato do vídeo (NV12) **na própria placa de vídeo** (Video
///   Processor do D3D11), e só essa imagem pequena (~1,4 MB em vez de ~8 MB) vem para a memória,
///   por um rodízio de 3 texturas: lê-se a do quadro anterior, sem a placa esperar;
/// - **não morre calada** quando o jogo entra/sai de tela cheia ou o Windows troca de modo
///   (`ACCESS_LOST`, causa do P7): a duplicação é recriada;
/// - **solta a tela ao parar** (causa do P6): tudo é largado quando a thread acaba.
///
/// Janela: recorta a área dela na tela (mostra o que estiver na frente, como o Discord).
/// O cursor do mouse não aparece na imagem.
#[cfg(target_os = "windows")]
mod dxgi {
    use std::mem::ManuallyDrop;

    use super::*;
    use windows::Win32::Foundation::{HMODULE, HWND, RECT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
        DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        IDXGIResource,
    };
    use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};
    use windows::core::Interface;

    /// Texturas de cópia em rodízio (a CPU lê uma enquanto a placa escreve em outra).
    const RING: usize = 3;
    /// Depois de perder o acesso (jogo trocando de modo, tela de senha do Windows...),
    /// tenta recriar neste ritmo.
    const RETRY: Duration = Duration::from_millis(250);

    /// Começa a capturar numa thread própria; volta quando a primeira etapa deu certo (ou não).
    pub fn open(source: Source) -> Result<Capture> {
        let (tx, frames) = mpsc::sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready) = mpsc::channel::<Result<(), String>>();
        let stop2 = stop.clone();
        std::thread::Builder::new().name("npc-captura".into()).spawn(move || {
            let mut ready_tx = Some(ready_tx);
            if let Err(e) = run(source, &tx, &stop2, &mut ready_tx) {
                match ready_tx.take() {
                    Some(r) => {
                        let _ = r.send(Err(format!("{e:#}")));
                    }
                    None => crate::errlog::note(format!("captura da tela parou: {e:#}")),
                }
            }
        })?;
        ready
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("a captura da tela não respondeu"))?
            .map_err(|e| anyhow!("{e}"))?;
        Ok(Capture { frames, stop: Some(Box::new(move || stop.store(true, Ordering::Relaxed))) })
    }

    /// Os ids da `xcap` no Windows são o HMONITOR/HWND cortado em 32 bits.
    fn handle(id: u32) -> *mut core::ffi::c_void {
        id as i32 as isize as *mut core::ffi::c_void
    }

    /// Área da janela na área de trabalho (sem a sombra invisível do Windows 10).
    fn window_rect(hwnd: HWND) -> Option<RECT> {
        let mut r = RECT::default();
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut r as *mut RECT as *mut core::ffi::c_void,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut r).is_ok()
        };
        ok.then_some(r)
    }

    fn run(
        source: Source,
        out: &mpsc::SyncSender<CapFrame>,
        stop: &AtomicBool,
        ready: &mut Option<mpsc::Sender<Result<(), String>>>,
    ) -> Result<()> {
        let window = match source {
            Source::Window(id) => Some(HWND(handle(id))),
            Source::Monitor(_) => None,
        };
        let monitor = match (source, window) {
            (_, Some(w)) => unsafe { MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST) },
            (Source::Monitor(id), None) => HMONITOR(handle(id)),
            _ => unreachable!(),
        };
        let mut dup = Duplicator::open(monitor)?;
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(()));
        }

        let interval = Duration::from_secs(1) / FPS;
        let mut next = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            next = (next + interval).max(Instant::now());

            // Janela: some com ela, espera se minimizada, acompanha se mudou de tela
            let crop = match window {
                None => None,
                Some(w) => {
                    if !unsafe { IsWindow(Some(w)) }.as_bool() {
                        return Err(anyhow!("a janela foi fechada"));
                    }
                    if unsafe { IsIconic(w) }.as_bool() {
                        continue;
                    }
                    let m = unsafe { MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST) };
                    if m != dup.monitor {
                        match Duplicator::open(m) {
                            Ok(d) => dup = d,
                            Err(e) => crate::errlog::note(format!("captura: a janela mudou de tela: {e:#}")),
                        }
                    }
                    match window_rect(w) {
                        Some(r) => Some(r),
                        None => continue,
                    }
                }
            };
            if let Some(frame) = dup.grab(crop)?
                && matches!(out.try_send(CapFrame::Yuv(frame)), Err(mpsc::TrySendError::Disconnected(_)))
            {
                return Ok(());
            }
        }
    }

    /// Redutor/conversor da placa de vídeo para um tamanho de entrada e de saída.
    struct Processor {
        size: (u32, u32, u32, u32),
        /// Precisa viver tanto quanto o processador e as views.
        _enumerator: ID3D11VideoProcessorEnumerator,
        vp: ID3D11VideoProcessor,
        /// Cópia do pedaço capturado (BGRA): a entrada do processador.
        input_tex: ID3D11Texture2D,
        input_view: ID3D11VideoProcessorInputView,
        /// Saída reduzida, em NV12.
        output_tex: ID3D11Texture2D,
        output_view: ID3D11VideoProcessorOutputView,
        staging: Vec<ID3D11Texture2D>,
    }

    struct Duplicator {
        monitor: HMONITOR,
        output: IDXGIOutput1,
        desc: DXGI_OUTPUT_DESC,
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        video: ID3D11VideoDevice,
        video_ctx: ID3D11VideoContext,
        dup: Option<IDXGIOutputDuplication>,
        last_retry: Option<Instant>,
        proc: Option<Processor>,
        /// Próxima textura do rodízio e a que tem um quadro esperando para ser lido.
        next: usize,
        pending: Option<usize>,
        has_image: bool,
    }

    impl Duplicator {
        /// Acha a placa de vídeo e a saída dessa tela e começa a duplicação.
        fn open(monitor: HMONITOR) -> Result<Self> {
            // Coordenadas em pixels de verdade (com a escala de 125%/150% do Windows, um
            // processo "sem DPI" recebe coordenadas encolhidas e o recorte sairia errado)
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
            let (adapter, output, desc) = find_output(&factory, monitor)?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                return Err(anyhow!("tela girada"));
            }
            let mut device = None;
            let mut ctx = None;
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )?;
            }
            let device = device.ok_or_else(|| anyhow!("sem placa de vídeo"))?;
            let ctx = ctx.ok_or_else(|| anyhow!("sem placa de vídeo"))?;
            let video: ID3D11VideoDevice = device.cast()?;
            let video_ctx: ID3D11VideoContext = ctx.cast()?;
            let dup = unsafe { output.DuplicateOutput(&device)? };
            let mut d = Self {
                monitor,
                output,
                desc,
                device,
                ctx,
                video,
                video_ctx,
                dup: Some(dup),
                last_retry: None,
                proc: None,
                next: 0,
                pending: None,
                has_image: false,
            };
            // Confere já que a placa reduz e converte (senão a WGC assume)
            let (w, h) = d.screen_size();
            let (ow, oh) = fit(w, h);
            d.processor(w, h, ow, oh)?;
            Ok(d)
        }

        fn screen_size(&self) -> (u32, u32) {
            let r = self.desc.DesktopCoordinates;
            ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32)
        }

        /// O quadro mais novo (reduzido, em I420), ou `None` se nada mudou.
        /// `crop` = área da janela, em coordenadas da área de trabalho.
        fn grab(&mut self, crop: Option<RECT>) -> Result<Option<I420>> {
            let Some(dup) = self.dup.clone() else {
                self.reopen();
                return self.flush();
            };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match unsafe { dup.AcquireNextFrame(0, &mut info, &mut resource) } {
                Ok(()) => {}
                // Nada mudou na tela: entrega o quadro que estava esperando, se houver
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return self.flush(),
                // Jogo entrou/saiu de tela cheia, mudou a resolução, tela de senha...: recria
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    self.dup = None;
                    return Ok(None);
                }
                Err(e) => return Err(anyhow!("captura da tela falhou: {e}")),
            }
            // Só o mouse mexeu: a imagem é a mesma
            let result = if info.LastPresentTime == 0 && self.has_image {
                Ok(None)
            } else {
                match resource.map(|r| r.cast::<ID3D11Texture2D>()) {
                    Some(Ok(tex)) => self.process(&tex, crop),
                    _ => Ok(None),
                }
            };
            let _ = unsafe { dup.ReleaseFrame() };
            result
        }

        /// Recria a duplicação depois de perder o acesso (sem pressa: a cada `RETRY`).
        fn reopen(&mut self) {
            if self.last_retry.is_some_and(|t| t.elapsed() < RETRY) {
                return;
            }
            self.last_retry = Some(Instant::now());
            // A resolução pode ter mudado
            if let Ok(desc) = unsafe { self.output.GetDesc() } {
                self.desc = desc;
            }
            match unsafe { self.output.DuplicateOutput(&self.device) } {
                Ok(d) => {
                    self.dup = Some(d);
                    self.last_retry = None;
                }
                Err(e) => crate::errlog::note(format!("captura: esperando a tela voltar ({e})")),
            }
        }

        /// Copia o pedaço que interessa, reduz e converte na placa e pede a cópia para a memória.
        /// Devolve o quadro **anterior** (já pronto), para a CPU nunca esperar a placa.
        fn process(&mut self, tex: &ID3D11Texture2D, crop: Option<RECT>) -> Result<Option<I420>> {
            let screen = self.desc.DesktopCoordinates;
            let mut t = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut t) };
            let r = match crop {
                Some(c) => RECT {
                    left: c.left.max(screen.left) - screen.left,
                    top: c.top.max(screen.top) - screen.top,
                    right: c.right.min(screen.right) - screen.left,
                    bottom: c.bottom.min(screen.bottom) - screen.top,
                },
                // A tela inteira é a imagem inteira (vale mesmo se as coordenadas vierem encolhidas)
                None => RECT { left: 0, top: 0, right: t.Width as i32, bottom: t.Height as i32 },
            };
            // Nunca copia fora da imagem
            let r = RECT {
                left: r.left.max(0),
                top: r.top.max(0),
                right: r.right.min(t.Width as i32),
                bottom: r.bottom.min(t.Height as i32),
            };
            // Janela fora da tela (ou pequena demais para o vídeo)
            if r.right - r.left < 16 || r.bottom - r.top < 16 {
                return Ok(None);
            }
            let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
            let (ow, oh) = fit(w, h);
            if self.proc.as_ref().is_none_or(|p| p.size != (w, h, ow, oh)) {
                self.pending = None; // quadro de outro tamanho: descarta
                self.processor(w, h, ow, oh)?;
            }
            let p = self.proc.as_ref().expect("acabei de criar");
            let region = D3D11_BOX {
                left: r.left as u32,
                top: r.top as u32,
                right: r.right as u32,
                bottom: r.bottom as u32,
                front: 0,
                back: 1,
            };
            unsafe {
                self.ctx.CopySubresourceRegion(
                    &p.input_tex.cast::<ID3D11Resource>()?,
                    0,
                    0,
                    0,
                    0,
                    &tex.cast::<ID3D11Resource>()?,
                    0,
                    Some(&region),
                );
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: ManuallyDrop::new(Some(p.input_view.clone())),
                    ..Default::default()
                };
                let blt = self.video_ctx.VideoProcessorBlt(&p.vp, &p.output_view, 0, std::slice::from_ref(&stream));
                ManuallyDrop::drop(&mut stream.pInputSurface);
                blt?;
                let slot = self.next;
                self.ctx
                    .CopyResource(&p.staging[slot].cast::<ID3D11Resource>()?, &p.output_tex.cast::<ID3D11Resource>()?);
                self.next = (slot + 1) % RING;
                self.has_image = true;
                match self.pending.replace(slot) {
                    Some(prev) => self.read(prev).map(Some),
                    None => Ok(None),
                }
            }
        }

        /// Entrega o quadro que estava esperando (a tela parou de mudar).
        fn flush(&mut self) -> Result<Option<I420>> {
            match self.pending.take() {
                Some(slot) => self.read(slot).map(Some),
                None => Ok(None),
            }
        }

        /// Lê uma textura do rodízio (NV12) para I420.
        fn read(&self, slot: usize) -> Result<I420> {
            let p = self.proc.as_ref().ok_or_else(|| anyhow!("sem processador"))?;
            let (_, _, w, h) = p.size;
            let (w, h) = (w as usize, h as usize);
            let res: ID3D11Resource = p.staging[slot].cast()?;
            let mut img = I420::new(w, h);
            unsafe {
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(&res, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                nv12_to_i420(m.pData as *const u8, m.RowPitch as usize, &mut img);
                self.ctx.Unmap(&res, 0);
            }
            Ok(img)
        }

        fn processor(&mut self, w: u32, h: u32, ow: u32, oh: u32) -> Result<()> {
            unsafe {
                let rate = DXGI_RATIONAL { Numerator: FPS, Denominator: 1 };
                let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: w,
                    InputHeight: h,
                    OutputFrameRate: rate,
                    OutputWidth: ow,
                    OutputHeight: oh,
                    Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                };
                let enumerator = self.video.CreateVideoProcessorEnumerator(&content)?;
                let input_ok = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)?;
                let output_ok = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)?;
                if input_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
                    || output_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
                {
                    return Err(anyhow!("a placa de vídeo não converte para NV12"));
                }
                let vp = self.video.CreateVideoProcessor(&enumerator, 0)?;
                // Entrada: RGB 0-255. Saída: BT.601 16-235 (o que o H.264 e quem assiste esperam).
                let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 };
                self.video_ctx.VideoProcessorSetStreamColorSpace(&vp, 0, &input_cs);
                self.video_ctx.VideoProcessorSetOutputColorSpace(&vp, &output_cs);
                self.video_ctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                // Sem "melhorias" automáticas do driver (gastam e mudam as cores)
                self.video_ctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);

                let texture = |w: u32, h: u32, format, usage, bind: u32, cpu: u32| -> Result<ID3D11Texture2D> {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: w,
                        Height: h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: usage,
                        BindFlags: bind,
                        CPUAccessFlags: cpu,
                        MiscFlags: 0,
                    };
                    let mut t = None;
                    self.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                    t.ok_or_else(|| anyhow!("CreateTexture2D falhou"))
                };
                let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
                let input_tex = texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_DEFAULT, rt, 0)?;
                let output_tex = texture(ow, oh, DXGI_FORMAT_NV12, D3D11_USAGE_DEFAULT, rt, 0)?;
                let read = D3D11_CPU_ACCESS_READ.0 as u32;
                let staging = (0..RING)
                    .map(|_| texture(ow, oh, DXGI_FORMAT_NV12, D3D11_USAGE_STAGING, 0, read))
                    .collect::<Result<Vec<_>>>()?;

                let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                    },
                };
                let mut input_view = None;
                self.video.CreateVideoProcessorInputView(&input_tex, &enumerator, &in_desc, Some(&mut input_view))?;
                let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut output_view = None;
                self.video.CreateVideoProcessorOutputView(
                    &output_tex,
                    &enumerator,
                    &out_desc,
                    Some(&mut output_view),
                )?;
                self.proc = Some(Processor {
                    size: (w, h, ow, oh),
                    _enumerator: enumerator,
                    vp,
                    input_tex,
                    input_view: input_view.ok_or_else(|| anyhow!("sem entrada do processador"))?,
                    output_tex,
                    output_view: output_view.ok_or_else(|| anyhow!("sem saída do processador"))?,
                    staging,
                });
                self.next = 0;
                Ok(())
            }
        }
    }

    /// A placa de vídeo e a saída que mostram esta tela.
    fn find_output(
        factory: &IDXGIFactory1,
        monitor: HMONITOR,
    ) -> Result<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> {
        for a in 0.. {
            let adapter = match unsafe { factory.EnumAdapters1(a) } {
                Ok(x) => x,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            for o in 0.. {
                let output = match unsafe { adapter.EnumOutputs(o) } {
                    Ok(x) => x,
                    Err(_) => break,
                };
                let desc = unsafe { output.GetDesc()? };
                if desc.Monitor == monitor {
                    return Ok((adapter, output.cast()?, desc));
                }
            }
        }
        Err(anyhow!("não achei a placa de vídeo desta tela"))
    }

    /// NV12 (Y cheio + UV intercalado com metade do tamanho) → I420 (U e V separados).
    ///
    /// # Safety
    /// `src` aponta para uma textura NV12 mapeada de `img.w`×`img.h` com `pitch` bytes por linha.
    unsafe fn nv12_to_i420(src: *const u8, pitch: usize, img: &mut I420) {
        let (w, h) = (img.w, img.h);
        unsafe {
            for y in 0..h {
                let row = std::slice::from_raw_parts(src.add(y * pitch), w);
                img.y[y * w..(y + 1) * w].copy_from_slice(row);
            }
            let uv = src.add(pitch * h);
            let cw = w / 2;
            for y in 0..h / 2 {
                let row = std::slice::from_raw_parts(uv.add(y * pitch), cw * 2);
                for x in 0..cw {
                    img.u[y * cw + x] = row[x * 2];
                    img.v[y * cw + x] = row[x * 2 + 1];
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Captura a tela principal de verdade e mede o custo por quadro na CPU (P14).
        /// A imagem não é salva: só confere o tamanho e que não veio preta.
        /// `cargo test -p npc-client --lib captura_dxgi -- --ignored --nocapture`
        #[test]
        #[ignore = "captura a tela de verdade: rodar à mão, num Windows"]
        fn captura_dxgi_da_tela_principal() {
            let monitors = xcap::Monitor::all().unwrap();
            let id = primary(&monitors).unwrap().id().unwrap();
            let mut dup = Duplicator::open(HMONITOR(handle(id))).expect("DXGI abre neste PC");
            let (sw, sh) = dup.screen_size();
            let mut got = None;
            let mut costs = vec![];
            for _ in 0..45 {
                let t = Instant::now();
                let f = dup.grab(None).unwrap();
                costs.push(t.elapsed());
                if f.is_some() {
                    got = f;
                }
                std::thread::sleep(Duration::from_secs(1) / FPS);
            }
            let img = got.expect("veio pelo menos um quadro");
            assert_eq!((img.w as u32, img.h as u32), fit(sw, sh));
            assert!(img.y.iter().any(|&v| v > 24), "imagem toda preta");
            costs.sort();
            // Quanto disso é ler a imagem pequena da placa (Map + NV12→I420)
            let mut reads: Vec<Duration> = (0..20)
                .map(|_| {
                    let t = Instant::now();
                    dup.read(0).unwrap();
                    t.elapsed()
                })
                .collect();
            reads.sort();
            println!("ler 1 quadro (Map + conversão): mediana {:?}", reads[reads.len() / 2]);
            println!(
                "tela {sw}x{sh} → {}x{}; custo na CPU por chamada: mediana {:?}, pior {:?}",
                img.w,
                img.h,
                costs[costs.len() / 2],
                costs.last().unwrap()
            );
        }

        #[test]
        fn nv12_vira_i420() {
            // 4x2: Y = 0..8; UV intercalado (U=100,V=200),(U=101,V=201); pitch com folga
            let pitch = 6;
            let mut buf = vec![0u8; pitch * 3];
            for y in 0..2 {
                for x in 0..4 {
                    buf[y * pitch + x] = (y * 4 + x) as u8;
                }
            }
            buf[pitch * 2..pitch * 2 + 4].copy_from_slice(&[100, 200, 101, 201]);
            let mut img = I420::new(4, 2);
            unsafe { nv12_to_i420(buf.as_ptr(), pitch, &mut img) };
            assert_eq!(img.y, (0..8).collect::<Vec<u8>>());
            assert_eq!(img.u, vec![100, 101]);
            assert_eq!(img.v, vec![200, 201]);
        }
    }
}

/// Windows, plano B: captura pelo Windows Graphics Capture (o mesmo do OBS e da Barra de Jogo).
///
/// Só é usada quando a captura DXGI (abaixo) não abre. Tem dois defeitos que a DXGI resolve:
/// a borda amarela (que no Windows 10 não dá para tirar, P15) e o custo para o jogo (manda
/// quadros na taxa do monitor e cada um vem em tamanho cheio para a memória, P14).
#[cfg(target_os = "windows")]
mod wgc {
    use super::*;
    use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::HMONITOR;
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::{Interface, factory};

    const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

    /// Começa a capturar numa thread própria; volta quando a primeira etapa deu certo (ou não).
    pub fn open(source: Source) -> Result<Capture> {
        let (tx, frames) = mpsc::sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready) = mpsc::channel::<Result<(), String>>();
        let stop2 = stop.clone();
        std::thread::Builder::new().name("npc-captura".into()).spawn(move || {
            let mut ready_tx = Some(ready_tx);
            if let Err(e) = run(source, &tx, &stop2, &mut ready_tx) {
                match ready_tx.take() {
                    Some(r) => {
                        let _ = r.send(Err(format!("{e:#}")));
                    }
                    // Já estava rodando: quem lê vê o canal fechar e mostra o erro
                    None => crate::errlog::note(format!("captura da tela parou: {e:#}")),
                }
            }
        })?;
        ready
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("a captura da tela não respondeu"))?
            .map_err(|e| anyhow!("não consegui capturar: {e}"))?;
        Ok(Capture { frames, stop: Some(Box::new(move || stop.store(true, Ordering::Relaxed))) })
    }

    /// Os ids da `xcap` no Windows são o HMONITOR/HWND cortado em 32 bits (o Windows garante
    /// que esses valores cabem em 32 bits com sinal).
    fn handle(id: u32) -> *mut core::ffi::c_void {
        id as i32 as isize as *mut core::ffi::c_void
    }

    fn item(source: Source) -> Result<GraphicsCaptureItem> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        Ok(unsafe {
            match source {
                Source::Monitor(id) => interop.CreateForMonitor(HMONITOR(handle(id)))?,
                Source::Window(id) => interop.CreateForWindow(HWND(handle(id)))?,
            }
        })
    }

    fn d3d_device() -> Result<ID3D11Device> {
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
        device.ok_or_else(|| anyhow!("sem placa de vídeo para capturar"))
    }

    fn run(
        source: Source,
        out: &mpsc::SyncSender<CapFrame>,
        stop: &AtomicBool,
        ready: &mut Option<mpsc::Sender<Result<(), String>>>,
    ) -> Result<()> {
        // WinRT nesta thread (se já estiver, tudo bem)
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        let item = item(source)?;
        let d3d = d3d_device()?;
        let ctx = unsafe { d3d.GetImmediateContext()? };
        let device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)? }.cast()?;
        let mut size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, FORMAT, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        // Sem a borda amarela, quando o Windows deixa (Windows 11)
        let _ = session.SetIsBorderRequired(false);
        // A janela fechou (ou a tela foi desconectada)
        let closed = Arc::new(AtomicBool::new(false));
        let closed2 = closed.clone();
        item.Closed(&windows::Foundation::TypedEventHandler::new(move |_, _| {
            closed2.store(true, Ordering::Relaxed);
            Ok(())
        }))?;
        session.StartCapture()?;
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(()));
        }

        let interval = Duration::from_secs(1) / FPS;
        let mut staging: Option<(ID3D11Texture2D, u32, u32)> = None;
        let result = loop {
            if stop.load(Ordering::Relaxed) {
                break Ok(());
            }
            if closed.load(Ordering::Relaxed) {
                break Err(anyhow!(if matches!(source, Source::Window(_)) {
                    "a janela foi fechada"
                } else {
                    "a tela foi desconectada"
                }));
            }
            let t = Instant::now();
            // Fica só com o quadro mais novo
            let mut latest = None;
            while let Ok(f) = pool.TryGetNextFrame() {
                if let Some(old) = latest.replace(f) {
                    let _ = old.Close();
                }
            }
            if let Some(frame) = latest {
                let content = frame.ContentSize()?;
                let copied = (|| -> Result<xcap::Frame> {
                    let surface = frame.Surface()?;
                    let tex: ID3D11Texture2D =
                        unsafe { surface.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
                    let w = (content.Width.max(1) as u32).min(texture_size(&tex).0);
                    let h = (content.Height.max(1) as u32).min(texture_size(&tex).1);
                    to_frame(&d3d, &ctx, &tex, w, h, &mut staging)
                })();
                let _ = frame.Close();
                // A janela mudou de tamanho: o "pool" acompanha
                if content.Width != size.Width || content.Height != size.Height {
                    size = content;
                    if size.Width > 0 && size.Height > 0 {
                        pool.Recreate(&device, FORMAT, 2, size)?;
                    }
                }
                match copied {
                    Ok(f) => {
                        if matches!(out.try_send(CapFrame::Rgba(f)), Err(mpsc::TrySendError::Disconnected(_))) {
                            break Ok(());
                        }
                    }
                    Err(e) => crate::errlog::note(format!("quadro da captura perdido: {e:#}")),
                }
            }
            std::thread::sleep(interval.saturating_sub(t.elapsed()));
        };
        let _ = session.Close();
        let _ = pool.Close();
        result
    }

    fn texture_size(tex: &ID3D11Texture2D) -> (u32, u32) {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut d) };
        (d.Width, d.Height)
    }

    /// Copia o quadro da placa de vídeo para a memória (RGBA), reaproveitando a textura de cópia.
    fn to_frame(
        d3d: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        w: u32,
        h: u32,
        staging: &mut Option<(ID3D11Texture2D, u32, u32)>,
    ) -> Result<xcap::Frame> {
        unsafe {
            if staging.as_ref().is_none_or(|(_, sw, sh)| (*sw, *sh) != (w, h)) {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Width = w;
                desc.Height = h;
                desc.MipLevels = 1;
                desc.ArraySize = 1;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut t = None;
                d3d.CreateTexture2D(&desc, None, Some(&mut t))?;
                *staging = Some((t.ok_or_else(|| anyhow!("CreateTexture2D falhou"))?, w, h));
            }
            let (st, _, _) = staging.as_ref().expect("acabei de criar");
            let region = D3D11_BOX { left: 0, top: 0, right: w, bottom: h, front: 0, back: 1 };
            let dst: ID3D11Resource = st.cast()?;
            ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, &tex.cast::<ID3D11Resource>()?, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            let src = mapped.pData as *const u8;
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts(src.add(y * mapped.RowPitch as usize), w as usize * 4);
                let out = &mut rgba[y * w as usize * 4..(y + 1) * w as usize * 4];
                for (o, i) in out.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    o.copy_from_slice(&[i[2], i[1], i[0], 255]);
                }
            }
            ctx.Unmap(&dst, 0);
            Ok(xcap::Frame::new(w, h, rgba))
        }
    }
}

/// Último quadro decodificado de uma tela (RGBA).
#[derive(Default)]
pub struct Picture {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
    /// Mudou desde a última vez que a interface pegou.
    pub fresh: bool,
}

/// Assistindo a tela de alguém: decodifica numa thread própria.
pub struct Viewer {
    pub author: i64,
    tx: mpsc::SyncSender<(bool, Vec<u8>)>,
    pub picture: Arc<Mutex<Picture>>,
    waiting_key: Arc<AtomicBool>,
}

impl Viewer {
    pub fn new(author: i64) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<(bool, Vec<u8>)>(8);
        let picture = Arc::new(Mutex::new(Picture::default()));
        let mut dec = Decoder::new()?;
        let pic = picture.clone();
        std::thread::Builder::new().name("npc-tela-ver".into()).spawn(move || {
            let mut rgba = Vec::new();
            while let Ok((_key, h264)) = rx.recv() {
                let Ok(Some(img)) = dec.decode(&h264) else { continue };
                let (w, h) = img.dimensions();
                rgba.resize(w * h * 4, 0);
                img.write_rgba8(&mut rgba);
                let mut p = pic.lock().unwrap();
                p.w = w as u32;
                p.h = h as u32;
                std::mem::swap(&mut p.rgba, &mut rgba);
                p.fresh = true;
            }
        })?;
        Ok(Self { author, tx, picture, waiting_key: Arc::new(AtomicBool::new(true)) })
    }

    /// Função para a rede entregar os quadros que chegam.
    pub fn incoming(&self) -> VideoIncoming {
        let (tx, author, waiting) = (self.tx.clone(), self.author, self.waiting_key.clone());
        Arc::new(move |from, key, h264: &[u8]| {
            if from != author {
                return;
            }
            // Perdeu um quadro (fila cheia): só volta num quadro completo
            if waiting.load(Ordering::Relaxed) && !key {
                return;
            }
            match tx.try_send((key, h264.to_vec())) {
                Ok(()) => waiting.store(false, Ordering::Relaxed),
                Err(_) => waiting.store(true, Ordering::Relaxed),
            }
        })
    }
}

/// Recebe quadros da rede: `(autor, é completo, h264)`.
pub type VideoIncoming = Arc<dyn Fn(i64, bool, &[u8]) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    /// P16: no PC do amigo só aparecia "Tela inteira". Uma janela cujo tamanho o Windows
    /// não informa (erro) tem que continuar na lista.
    #[test]
    fn janela_sem_tamanho_informado_continua_na_lista() {
        let base = || WindowInfo { id: Some(1), minimized: false, mine: false, size: None, title: "Jogo".into() };
        assert_eq!(base().check(), Ok(()));
        assert_eq!(WindowInfo { size: Some((1920, 1080)), ..base() }.check(), Ok(()));
        assert_eq!(WindowInfo { size: Some((50, 50)), ..base() }.check(), Err("pequena demais"));
        assert_eq!(WindowInfo { minimized: true, ..base() }.check(), Err("minimizada"));
        assert_eq!(WindowInfo { mine: true, ..base() }.check(), Err("do próprio NPC"));
        assert_eq!(WindowInfo { title: "  ".into(), ..base() }.check(), Err("sem título"));
        assert_eq!(WindowInfo { id: None, ..base() }.check(), Err("sem id"));
    }

    /// A prévia de um quadro que já veio em I420 (DXGI) mostra as cores certas.
    #[test]
    fn cores_voltam_do_i420_para_rgb() {
        for rgb in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [128, 128, 128], [255, 255, 255], [20, 20, 20]] {
            let rgba: Vec<u8> = (0..4 * 4).flat_map(|_| [rgb[0], rgb[1], rgb[2], 255]).collect();
            let mut img = I420::new(4, 4);
            rgba_to_i420(&rgba, 4, 4, &mut img);
            let back = img.rgb_at(1, 1);
            for c in 0..3 {
                assert!((back[c] as i32 - rgb[c] as i32).abs() <= 4, "{rgb:?} voltou {back:?}");
            }
        }
    }

    #[test]
    fn tamanho_de_saida() {
        assert_eq!(fit(1920, 1080), (1280, 720));
        assert_eq!(fit(2560, 1440), (1280, 720));
        assert_eq!(fit(800, 600), (800, 600));
        assert_eq!(fit(3440, 1440), (1280, 534)); // ultrawide
        assert_eq!(fit(1081, 721), (1078, 720)); // sempre par
    }

    /// Tela falsa de 1080p → H.264 → de volta: tamanho certo e cores parecidas.
    #[test]
    fn quadro_em_i420_vai_direto_para_o_video() {
        // Como chega da captura DXGI: já em 1280x720 e I420
        let rgba: Vec<u8> = (0..1280 * 720).flat_map(|_| [30u8, 160, 220, 255]).collect();
        let mut img = I420::new(1280, 720);
        rgba_to_i420(&rgba, 1280, 720, &mut img);
        let mut enc = FrameEncoder::new().unwrap();
        let (key, h264) = enc.encode_i420(&img, false).unwrap().expect("quadro");
        assert!(key);
        let mut dec = Decoder::new().unwrap();
        let out = dec.decode(&h264).unwrap().expect("decodificou");
        assert_eq!(out.dimensions(), (1280, 720));
        let mut back = vec![0u8; 1280 * 720 * 4];
        out.write_rgba8(&mut back);
        let px = &back[(360 * 1280 + 640) * 4..][..3];
        for (c, want) in px.iter().zip([30, 160, 220]) {
            assert!((*c as i32 - want).abs() < 20, "cor {px:?}");
        }
    }

    #[test]
    fn codifica_e_decodifica() {
        let (w, h) = (1920u32, 1080u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            let x = (i as u32 % w) as u8;
            px.copy_from_slice(&[200, x, 40, 255]);
        }
        let mut enc = FrameEncoder::new().unwrap();
        let (key, h264) = enc.encode(&rgba, w, h, false).unwrap().expect("quadro");
        assert!(key, "o primeiro quadro é completo");
        let viewer = Viewer::new(7).unwrap();
        let send = viewer.incoming();
        send(8, true, &h264); // de outra pessoa: ignora
        send(7, true, &h264);
        let start = Instant::now();
        while !viewer.picture.lock().unwrap().fresh {
            assert!(start.elapsed() < Duration::from_secs(5), "não decodificou");
            std::thread::sleep(Duration::from_millis(10));
        }
        let p = viewer.picture.lock().unwrap();
        assert_eq!((p.w, p.h), (1280, 720));
        let px = &p.rgba[(360 * 1280 + 10) * 4..][..3];
        assert!((px[0] as i32 - 200).abs() < 20 && (px[2] as i32 - 40).abs() < 20, "cor {px:?}");

        // Depois sai parcial, e o pedido de quadro completo funciona
        let (key, _) = enc.encode(&rgba, w, h, false).unwrap().unwrap_or((false, vec![]));
        assert!(!key);
        let (key, _) = enc.encode(&rgba, w, h, true).unwrap().expect("quadro");
        assert!(key);
    }

    /// Mede o custo por quadro (rodar com `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn custo_por_quadro() {
        let (w, h) = (1920u32, 1080u32);
        let mut enc = FrameEncoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        let mut out = vec![0u8; 1280 * 720 * 4];
        let (mut te, mut td, mut bytes, n) = (Duration::ZERO, Duration::ZERO, 0, 60);
        for f in 0..n {
            // Algo se mexendo na tela (pior que um desktop parado)
            for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i % w as usize, i / w as usize);
                let v = ((x + f * 8) ^ (y + f * 3)) as u8;
                px.copy_from_slice(&[v, v.wrapping_mul(3), (x / 7) as u8, 255]);
            }
            let t = Instant::now();
            let Some((_, h264)) = enc.encode(&rgba, w, h, false).unwrap() else { continue };
            te += t.elapsed();
            bytes += h264.len();
            let t = Instant::now();
            if let Ok(Some(img)) = dec.decode(&h264) {
                img.write_rgba8(&mut out);
            }
            td += t.elapsed();
        }
        println!(
            "1080p→720p: enviar {:.1} ms/quadro, assistir {:.1} ms/quadro, {:.2} Mbps a {FPS} q/s",
            te.as_secs_f64() * 1000.0 / n as f64,
            td.as_secs_f64() * 1000.0 / n as f64,
            bytes as f64 * 8.0 / n as f64 * FPS as f64 / 1e6
        );
    }
}
