//! Voz: microfone → Opus → rede, e rede → Opus → mixer → alto-falante.
//!
//! ```text
//! microfone (cpal) ─ mono ─ 48 kHz ─ quadros de 20 ms ─ detecção de fala ─ Opus ─▶ datagrama
//! datagrama ─▶ buffer de jitter (por pessoa) ─ Opus ─ mixer ─ taxa do dispositivo ─▶ alto-falante
//! ```
//!
//! Tudo roda nas threads de áudio do cpal; a interface só lê os níveis (quem está falando).
//! Sem cancelamento de eco: o recomendado é usar fone de ouvido.

pub mod dsp;
pub mod jitter;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use npc_common::protocol::voice_packet;
use tokio::sync::mpsc::UnboundedSender;

use dsp::{Agc, FRAME, RATE, Resampler, Vad, rms, soft_clip};
use jitter::PeerStream;

/// ~32 kbps: voz clara gastando pouco (≈ 4 KB/s por pessoa falando).
const BITRATE: i32 = 32_000;

/// Aperte para falar ligado? (aí o microfone só transmite com o atalho apertado; ver `hotkey`)
pub static PTT_ON: AtomicBool = AtomicBool::new(false);
/// O atalho do aperte para falar está apertado agora?
pub static PTT_HELD: AtomicBool = AtomicBool::new(false);

/// Estado dividido entre as threads de áudio e a interface.
struct Shared {
    peers: Mutex<HashMap<i64, PeerStream>>,
    /// Volume de cada pessoa só para mim (1.0 = normal, 0 = silenciada, até 2.0).
    volumes: Mutex<HashMap<i64, f32>>,
    muted: AtomicBool,
    deafened: AtomicBool,
    /// Filtro de ruído no microfone (ventilador, teclado...).
    noise_filter: AtomicBool,
    /// Meu nível (f32 em bits) e se estou transmitindo.
    my_level: AtomicU32,
    speaking: AtomicBool,
}

impl Shared {
    /// Um quadro de 20 ms com todo mundo misturado.
    fn mix(&self, out: &mut [f32; FRAME]) {
        out.fill(0.0);
        let mut tmp = [0.0f32; FRAME];
        let volumes = self.volumes.lock().unwrap().clone();
        let mut peers = self.peers.lock().unwrap();
        for (id, p) in peers.iter_mut() {
            // Sempre tira do buffer (mesmo silenciada), para não acumular atraso
            if p.pop(&mut tmp) {
                let v = volumes.get(id).copied().unwrap_or(1.0);
                out.iter_mut().zip(tmp.iter()).for_each(|(o, t)| *o += t * v);
            }
        }
        // Evita estourar quando várias pessoas falam juntas (ou com volume alto)
        out.iter_mut().for_each(|s| *s = soft_clip(*s));
    }
}

/// Recebe pacotes de voz da rede (autor, sequência, Opus).
pub type Incoming = Arc<dyn Fn(i64, u16, &[u8]) + Send + Sync>;

pub struct VoiceEngine {
    shared: Arc<Shared>,
    _input: Option<Stream>,
    _output: Stream,
    /// Aviso para mostrar (ex.: sem microfone).
    pub warning: Option<String>,
}

impl VoiceEngine {
    /// Abre o microfone e o alto-falante padrão. Os pacotes saem por `send`.
    pub fn start(send: UnboundedSender<Vec<u8>>) -> Result<Self> {
        let shared = Arc::new(Shared {
            peers: Mutex::new(HashMap::new()),
            volumes: Mutex::new(HashMap::new()),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            noise_filter: AtomicBool::new(true),
            my_level: AtomicU32::new(0),
            speaking: AtomicBool::new(false),
        });
        let host = cpal::default_host();
        let output = build_output(&host, shared.clone()).context("não consegui abrir o alto-falante")?;
        let (input, warning) = match build_input(&host, shared.clone(), send) {
            Ok(s) => (Some(s), None),
            Err(e) => (None, Some(format!("Sem microfone ({e:#}). Você só vai ouvir."))),
        };
        Ok(Self { shared, _input: input, _output: output, warning })
    }

    /// Função para a rede entregar os pacotes que chegam.
    pub fn incoming(&self) -> Incoming {
        let shared = self.shared.clone();
        Arc::new(move |author, seq, opus| {
            if shared.deafened.load(Ordering::Relaxed) {
                return;
            }
            let mut peers = shared.peers.lock().unwrap();
            let p = match peers.entry(author) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => match PeerStream::new() {
                    Ok(p) => e.insert(p),
                    Err(_) => return,
                },
            };
            p.push(seq, opus);
        })
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_noise_filter(&self, on: bool) {
        self.shared.noise_filter.store(on, Ordering::Relaxed);
    }

    /// Só o microfone, para o teste fora da call: mede o nível e não envia nada.
    pub fn mic_test() -> Result<Self> {
        let (send, _) = tokio::sync::mpsc::unbounded_channel();
        let engine = Self::start(send)?;
        match &engine.warning {
            Some(w) => Err(anyhow!("{w}")),
            None => Ok(engine),
        }
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.shared.deafened.store(deafened, Ordering::Relaxed);
        if deafened {
            self.shared.peers.lock().unwrap().clear();
        }
    }

    /// Volume de uma pessoa só para mim (0 = silenciada; até 2.0 = o dobro).
    pub fn set_volume(&self, user_id: i64, volume: f32) {
        self.shared.volumes.lock().unwrap().insert(user_id, volume.clamp(0.0, 2.0));
    }

    /// Tira quem saiu da call.
    pub fn retain_peers(&self, ids: &[i64]) {
        self.shared.peers.lock().unwrap().retain(|id, _| ids.contains(id));
    }

    /// Estou falando agora?
    pub fn me_speaking(&self) -> bool {
        self.shared.speaking.load(Ordering::Relaxed)
    }

    /// Quem está falando agora (por id).
    pub fn speaking_peers(&self) -> Vec<i64> {
        self.shared.peers.lock().unwrap().iter().filter(|(_, p)| p.level > 0.01).map(|(id, _)| *id).collect()
    }

    pub fn my_level(&self) -> f32 {
        f32::from_bits(self.shared.my_level.load(Ordering::Relaxed))
    }
}

/// Nomes do microfone e da saída de som padrão.
pub fn device_names() -> (Option<String>, Option<String>) {
    let host = cpal::default_host();
    let name = |d: Option<cpal::Device>| d.and_then(|d| d.description().ok()).map(|x| x.to_string());
    (name(host.default_input_device()), name(host.default_output_device()))
}

/// Tira o ruído de fundo de um quadro de 20 ms (o RNNoise trabalha em pedaços de 10 ms,
/// na escala de amostras de 16 bits).
fn denoise_frame(state: &mut nnnoiseless::DenoiseState, frame: &mut [f32], clean: &mut [f32; FRAME]) {
    const N: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
    for v in frame.iter_mut() {
        *v *= 32767.0;
    }
    for (inp, out) in frame.chunks_exact(N).zip(clean.chunks_exact_mut(N)) {
        state.process_frame(out, inp);
    }
    for (v, c) in frame.iter_mut().zip(clean.iter()) {
        *v = (c / 32767.0).clamp(-1.0, 1.0);
    }
}

/// O erro deixa o aparelho sem funcionar? (senão é passageiro: engasgo, troca de aparelho...)
fn is_serious(kind: cpal::ErrorKind) -> bool {
    use cpal::ErrorKind::*;
    matches!(kind, DeviceNotAvailable | HostUnavailable | PermissionDenied | StreamInvalidated)
}

/// Erro do áudio durante a call: só o que derruba o aparelho vira aviso na tela;
/// o resto fica só anotado no `npc-erros.log`.
fn audio_error(what: &str, e: &cpal::Error) {
    if is_serious(e.kind()) {
        crate::errlog::report(format!("{what} parou de funcionar: {e}"));
    } else {
        crate::errlog::note(format!("Aviso do áudio ({what}, {:?}): {e}", e.kind()));
    }
}

/// Pede buffers de 20 ms (o padrão do ALSA pode passar de 100 ms de atraso).
fn low_latency(supported: &cpal::SupportedStreamConfig) -> cpal::StreamConfig {
    let mut config = supported.config();
    let frames = supported.sample_rate() / 50;
    if let cpal::SupportedBufferSize::Range { min, max } = supported.buffer_size()
        && (*min..=*max).contains(&frames)
    {
        config.buffer_size = cpal::BufferSize::Fixed(frames);
    }
    config
}

/// Converte qualquer formato de amostra que o dispositivo use para f32.
fn to_f32<T: cpal::Sample>(s: T) -> f32
where
    f32: cpal::FromSample<T>,
{
    s.to_sample::<f32>()
}

fn build_input(host: &cpal::Host, shared: Arc<Shared>, send: UnboundedSender<Vec<u8>>) -> Result<Stream> {
    let device = host.default_input_device().ok_or_else(|| anyhow!("nenhum microfone encontrado"))?;
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    let config = low_latency(&supported);
    let channels = config.channels as usize;

    let mut encoder = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip)?;
    encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
    // Recupera pacotes perdidos com a ajuda do próximo
    encoder.set_inband_fec(true)?;
    encoder.set_packet_loss_perc(5)?;

    let mut resampler = Resampler::new(config.sample_rate, RATE);
    let mut mono = Vec::with_capacity(4096);
    let mut pending: Vec<f32> = Vec::with_capacity(4096);
    let mut vad = Vad::new();
    let mut agc = Agc::new();
    let mut denoise = nnnoiseless::DenoiseState::new();
    let mut clean = [0f32; FRAME];
    let mut seq: u16 = 0;
    let mut opus_buf = vec![0u8; voice_packet::MAX_OPUS];

    let mut on_samples = move |data: &mut dyn Iterator<Item = f32>| {
        // Mistura os canais em mono
        mono.clear();
        let mut acc = 0.0;
        for (i, s) in data.enumerate() {
            acc += s;
            if (i + 1) % channels == 0 {
                mono.push(acc / channels as f32);
                acc = 0.0;
            }
        }
        resampler.process(&mono, &mut pending);
        while pending.len() >= FRAME {
            let mut frame: Vec<f32> = pending.drain(..FRAME).collect();
            if shared.noise_filter.load(Ordering::Relaxed) {
                denoise_frame(&mut denoise, &mut frame, &mut clean);
            }
            let level = rms(&frame);
            shared.my_level.store(level.to_bits(), Ordering::Relaxed);
            // Aperte para falar: transmite tudo enquanto o atalho está apertado (sem detector de voz)
            let voice = vad.active(level);
            let open = if PTT_ON.load(Ordering::Relaxed) { PTT_HELD.load(Ordering::Relaxed) } else { voice };
            let talking = open && !shared.muted.load(Ordering::Relaxed);
            shared.speaking.store(talking && level > 0.01, Ordering::Relaxed);
            if !talking {
                continue; // silêncio ou mutado: não envia nada
            }
            agc.process(&mut frame, true);
            if let Ok(n) = encoder.encode_float(&frame, &mut opus_buf) {
                let _ = send.send(voice_packet::client(seq, &opus_buf[..n]));
                seq = seq.wrapping_add(1);
            }
        }
    };

    let err = |e: cpal::Error| audio_error("O microfone", &e);
    let stream = match format {
        SampleFormat::F32 => device.build_input_stream::<f32, _, _>(
            config,
            move |d: &[f32], _| on_samples(&mut d.iter().copied()),
            err,
            None,
        )?,
        SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
            config,
            move |d: &[i16], _| on_samples(&mut d.iter().map(|s| to_f32(*s))),
            err,
            None,
        )?,
        SampleFormat::U16 => device.build_input_stream::<u16, _, _>(
            config,
            move |d: &[u16], _| on_samples(&mut d.iter().map(|s| to_f32(*s))),
            err,
            None,
        )?,
        SampleFormat::I32 => device.build_input_stream::<i32, _, _>(
            config,
            move |d: &[i32], _| on_samples(&mut d.iter().map(|s| to_f32(*s))),
            err,
            None,
        )?,
        other => return Err(anyhow!("formato de áudio do microfone não suportado: {other:?}")),
    };
    stream.play()?;
    Ok(stream)
}

fn build_output(host: &cpal::Host, shared: Arc<Shared>) -> Result<Stream> {
    let device = host.default_output_device().ok_or_else(|| anyhow!("nenhum alto-falante encontrado"))?;
    let supported = device.default_output_config()?;
    let format = supported.sample_format();
    let config = low_latency(&supported);
    let channels = config.channels as usize;

    let mut resampler = Resampler::new(RATE, config.sample_rate);
    let mut queue: VecDeque<f32> = VecDeque::with_capacity(8192);
    let mut frame = [0.0f32; FRAME];
    let mut converted = Vec::with_capacity(2048);

    // Gera o próximo pedaço de áudio (mono, na taxa do dispositivo) conforme o alto-falante pede
    let mut next_sample = move || -> f32 {
        if queue.is_empty() {
            if shared.deafened.load(Ordering::Relaxed) {
                frame.fill(0.0);
            } else {
                shared.mix(&mut frame);
            }
            converted.clear();
            resampler.process(&frame, &mut converted);
            queue.extend(converted.iter().copied());
        }
        queue.pop_front().unwrap_or(0.0)
    };

    let err = |e: cpal::Error| audio_error("O alto-falante", &e);
    macro_rules! out_stream {
        ($t:ty) => {
            device.build_output_stream::<$t, _, _>(
                config,
                move |d: &mut [$t], _| {
                    for chunk in d.chunks_mut(channels) {
                        let v = next_sample();
                        for s in chunk {
                            *s = <$t as cpal::Sample>::from_sample(v);
                        }
                    }
                },
                err,
                None,
            )?
        };
    }
    let stream = match format {
        SampleFormat::F32 => out_stream!(f32),
        SampleFormat::I16 => out_stream!(i16),
        SampleFormat::U16 => out_stream!(u16),
        SampleFormat::I32 => out_stream!(i32),
        other => return Err(anyhow!("formato de áudio do alto-falante não suportado: {other:?}")),
    };
    stream.play()?;
    Ok(stream)
}

#[cfg(test)]
mod denoise_tests {
    use super::*;

    #[test]
    fn filtro_tira_chiado_constante() {
        // Chiado (ruído branco fraco): depois de alguns quadros o filtro baixa bem o nível
        let mut state = nnnoiseless::DenoiseState::new();
        let mut clean = [0f32; FRAME];
        let mut x: u32 = 12345;
        let mut noise = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32 - 0.5) * 0.05
        };
        let mut last = (0.0, 0.0);
        for _ in 0..100 {
            let mut frame: Vec<f32> = (0..FRAME).map(|_| noise()).collect();
            let before = rms(&frame);
            denoise_frame(&mut state, &mut frame, &mut clean);
            last = (before, rms(&frame));
        }
        assert!(last.1 < last.0 * 0.8, "antes {} depois {}", last.0, last.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// O caminho completo sem dispositivos: quadros → Opus → pacote → buffer → mixer.
    #[test]
    fn duas_pessoas_misturadas() {
        let shared = Shared {
            peers: Mutex::new(HashMap::new()),
            volumes: Mutex::new(HashMap::new()),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            noise_filter: AtomicBool::new(false),
            my_level: AtomicU32::new(0),
            speaking: AtomicBool::new(false),
        };
        let mut enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let mut phase = 0.0f32;
        for author in [1i64, 2] {
            let mut p = PeerStream::new().unwrap();
            for seq in 0..5u16 {
                let mut f = [0.0f32; FRAME];
                for s in &mut f {
                    *s = phase.sin() * 0.2;
                    phase += 0.06;
                }
                let pkt = voice_packet::client(seq, &enc.encode_vec_float(&f, 400).unwrap());
                let (sq, opus) = voice_packet::parse_client(&pkt).unwrap();
                p.push(sq, opus);
            }
            shared.peers.lock().unwrap().insert(author, p);
        }
        let mut out = [0.0f32; FRAME];
        for _ in 0..4 {
            shared.mix(&mut out);
        }
        assert!(rms(&out) > 0.05, "tem som misturado");
        assert!(out.iter().all(|s| s.abs() <= 1.0));
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;

    #[test]
    fn volume_por_pessoa() {
        let shared = Shared {
            peers: Mutex::new(HashMap::new()),
            volumes: Mutex::new(HashMap::new()),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            noise_filter: AtomicBool::new(false),
            my_level: AtomicU32::new(0),
            speaking: AtomicBool::new(false),
        };
        let mut enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let mut p = PeerStream::new().unwrap();
        let mut phase = 0.0f32;
        for seq in 0..8u16 {
            let mut f = [0.0f32; FRAME];
            for s in &mut f {
                *s = phase.sin() * 0.2;
                phase += 0.06;
            }
            p.push(seq, &enc.encode_vec_float(&f, 400).unwrap());
        }
        shared.peers.lock().unwrap().insert(7, p);
        let mut out = [0.0f32; FRAME];
        shared.mix(&mut out);
        shared.mix(&mut out);
        let normal = rms(&out);
        // Silenciada só para mim: some do som, mas continua "falando" (nível antes do volume)
        shared.volumes.lock().unwrap().insert(7, 0.0);
        shared.mix(&mut out);
        assert_eq!(rms(&out), 0.0);
        assert!(shared.peers.lock().unwrap()[&7].level > 0.05);
        shared.volumes.lock().unwrap().insert(7, 2.0);
        shared.mix(&mut out);
        assert!(rms(&out) > normal * 1.5, "mais alto");
    }
}

#[cfg(test)]
mod audio_error_tests {
    use super::*;

    #[test]
    fn so_o_que_derruba_o_aparelho_vira_aviso() {
        use cpal::ErrorKind::*;
        for k in [DeviceNotAvailable, HostUnavailable, PermissionDenied, StreamInvalidated] {
            assert!(is_serious(k), "{k:?} devia aparecer na tela");
        }
        for k in [Xrun, DeviceChanged, DeviceBusy, RealtimeDenied, BackendError] {
            assert!(!is_serious(k), "{k:?} devia ir só para o log");
        }
    }
}
