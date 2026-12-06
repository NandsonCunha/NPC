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

use anyhow::{Context, Result, anyhow};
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
        // A tela mudou de tamanho (ex.: trocou de janela): recomeça o codificador
        if self.buf.as_ref().is_none_or(|b| (b.w, b.h) != (ow as usize, oh as usize)) {
            self.enc = encoder()?;
            self.buf = Some(I420::new(ow as usize, oh as usize));
            self.last_key = None;
        }
        let buf = self.buf.as_mut().expect("acabei de criar");
        rgba_to_i420(rgba, w as usize, h as usize, buf);
        let key_due = self.last_key.is_none_or(|t| t.elapsed() >= KEY_EVERY);
        if force_key || key_due {
            self.enc.force_intra_frame();
        }
        let yuv = YUVSlices::new((&buf.y, &buf.u, &buf.v), (buf.w, buf.h), (buf.w, buf.w / 2, buf.w / 2));
        let bs = self.enc.encode(&yuv)?;
        let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        if matches!(bs.frame_type(), FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        if key {
            self.last_key = Some(Instant::now());
        }
        Ok(Some((key, bs.to_vec())))
    }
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
}

impl Sharer {
    /// Abre a escolha de tela do sistema (no Wayland, a janela do KDE/GNOME) e começa.
    /// `out` recebe pacotes prontos (`video_packet::client`); `need_key` vem da rede
    /// (fila cheia) e de quem começou a assistir.
    pub fn start(out: tokio::sync::mpsc::Sender<Vec<u8>>, need_key: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ShareState::Choosing));
        let (stop2, key2, state2) = (stop.clone(), need_key.clone(), state.clone());
        std::thread::Builder::new()
            .name("npc-tela".into())
            .spawn(move || {
                let end = match capture_loop(&out, &stop2, &key2, &state2) {
                    Ok(()) => None,
                    Err(e) => Some(format!("{e:#}")),
                };
                *state2.lock().unwrap() = ShareState::Ended(end);
            })
            .expect("thread da tela");
        Self { stop, need_key, state }
    }

    pub fn state(&self) -> ShareState {
        self.state.lock().unwrap().clone()
    }

    /// Alguém começou a assistir: o próximo quadro sai completo.
    pub fn request_key(&self) {
        self.need_key.store(true, Ordering::Relaxed);
    }
}

impl Drop for Sharer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn capture_loop(
    out: &tokio::sync::mpsc::Sender<Vec<u8>>,
    stop: &AtomicBool,
    need_key: &AtomicBool,
    state: &Mutex<ShareState>,
) -> Result<()> {
    let monitors = xcap::Monitor::all().map_err(|e| anyhow!("{e}"))?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or(monitors.first())
        .ok_or_else(|| anyhow!("nenhuma tela encontrada"))?;
    // No Wayland isto abre a janela do sistema para escolher a tela ou a janela
    #[cfg(target_os = "windows")]
    let (recorder, frames) = monitor
        .video_recorder_with_options(xcap::VideoRecorderOptions::default().fps(FPS))
        .map_err(|e| anyhow!("{e}"))
        .context("não consegui capturar a tela")?;
    #[cfg(not(target_os = "windows"))]
    let (recorder, frames) =
        monitor.video_recorder().map_err(|e| anyhow!("{e}")).context("o compartilhamento foi cancelado")?;
    recorder.start().map_err(|e| anyhow!("{e}"))?;
    *state.lock().unwrap() = ShareState::Live;

    let mut enc = FrameEncoder::new()?;
    let interval = Duration::from_secs(1) / FPS;
    let mut next = Instant::now();
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        // A captura pode vir a 60 quadros/s: pega o mais novo e descarta o resto
        let mut frame = match frames.recv_timeout(Duration::from_millis(200)) {
            Ok(f) => f,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(anyhow!("a captura da tela parou")),
        };
        while let Ok(f) = frames.try_recv() {
            frame = f;
        }
        let now = Instant::now();
        if now < next {
            continue;
        }
        next = (next + interval).max(now);
        if frame.raw.len() < (frame.width * frame.height * 4) as usize {
            continue;
        }
        let force = need_key.swap(false, Ordering::Relaxed);
        if let Some((key, h264)) = enc.encode(&frame.raw, frame.width, frame.height, force)? {
            match out.try_send(video_packet::client(key, &h264)) {
                Ok(()) => {}
                // Rede atrasada: este quadro se perde, o próximo vai completo
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => need_key.store(true, Ordering::Relaxed),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break Ok(()),
            }
        }
    };
    let _ = recorder.stop();
    result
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
