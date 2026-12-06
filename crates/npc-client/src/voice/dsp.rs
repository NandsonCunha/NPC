//! Processamento simples de áudio: reamostragem, nível (volume) e detecção de fala.

/// Taxa do Opus e do mixer interno.
pub const RATE: u32 = 48_000;
/// 20 ms a 48 kHz.
pub const FRAME: usize = 960;

/// Reamostragem linear (suficiente para voz). Guarda o estado entre blocos.
pub struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
    passthrough: bool,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, pos: 0.0, last: 0.0, passthrough: from == to }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.passthrough {
            out.extend_from_slice(input);
            return;
        }
        if input.is_empty() {
            return;
        }
        // buf[0] é a última amostra do bloco anterior
        let n = input.len() as f64;
        let at = |i: usize| if i == 0 { self.last } else { input[i - 1] };
        while self.pos < n {
            let i = self.pos.floor() as usize;
            let f = (self.pos - i as f64) as f32;
            out.push(at(i) * (1.0 - f) + at(i + 1) * f);
            self.pos += self.step;
        }
        self.pos -= n;
        self.last = input[input.len() - 1];
    }
}

/// Nível RMS de um bloco (0 = silêncio, ~0,3 = voz alta).
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Detecção de fala com "segura": continua enviando um pouco depois que a voz para,
/// para não cortar o fim das palavras. Em silêncio, nada é enviado (economiza internet).
pub struct Vad {
    threshold: f32,
    hangover: u32,
    left: u32,
}

impl Vad {
    pub fn new() -> Self {
        // ~-42 dBFS; segura 300 ms (15 quadros)
        Self { threshold: 0.008, hangover: 15, left: 0 }
    }

    pub fn active(&mut self, level: f32) -> bool {
        if level >= self.threshold {
            self.left = self.hangover;
        } else if self.left > 0 {
            self.left -= 1;
        }
        self.left > 0
    }
}

impl Default for Vad {
    fn default() -> Self {
        Self::new()
    }
}

/// Ajuste automático de volume do microfone (como o do Discord): quem fala baixo
/// sobe, quem fala alto desce, e nada estoura. Só aprende com quadros de fala.
pub struct Agc {
    gain: f32,
}

impl Agc {
    /// Nível de fala desejado (RMS ≈ -18 dBFS).
    pub const TARGET: f32 = 0.125;
    pub const MAX_GAIN: f32 = 8.0;
    pub const MIN_GAIN: f32 = 0.5;

    pub fn new() -> Self {
        Self { gain: 1.0 }
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    pub fn process(&mut self, frame: &mut [f32], speech: bool) {
        if speech {
            let level = rms(frame);
            if level > 1e-4 {
                let want = (Self::TARGET / level).clamp(Self::MIN_GAIN, Self::MAX_GAIN);
                // Desce rápido (evita estourar) e sobe devagar (não "bombeia" o ruído)
                let speed = if want < self.gain { 0.3 } else { 0.06 };
                self.gain += (want - self.gain) * speed;
            }
        }
        for s in frame.iter_mut() {
            *s = soft_clip(*s * self.gain);
        }
    }
}

impl Default for Agc {
    fn default() -> Self {
        Self::new()
    }
}

/// Limita sem estalar: linear até 0,8 e depois encosta suavemente em 1,0.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE { x } else { x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reamostra_44_1_para_48() {
        let mut r = Resampler::new(44_100, RATE);
        let mut out = vec![];
        for _ in 0..10 {
            r.process(&vec![0.5; 441], &mut out);
        }
        // 4410 amostras a 44,1 kHz = 100 ms = 4800 a 48 kHz (±1)
        assert!((out.len() as i64 - 4800).abs() <= 1, "{}", out.len());
        assert!(out[10..].iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn mesma_taxa_nao_mexe() {
        let mut r = Resampler::new(RATE, RATE);
        let mut out = vec![];
        r.process(&[0.1, 0.2], &mut out);
        assert_eq!(out, [0.1, 0.2]);
    }

    #[test]
    fn deteccao_de_fala_segura_um_pouco() {
        let mut v = Vad::new();
        assert!(!v.active(0.0));
        assert!(v.active(0.2));
        for _ in 0..14 {
            assert!(v.active(0.0), "ainda segurando");
        }
        assert!(!v.active(0.0));
    }

    fn seno(amp: f32) -> Vec<f32> {
        (0..FRAME).map(|i| amp * (i as f32 * 0.05).sin()).collect()
    }

    #[test]
    fn agc_sobe_quem_fala_baixo_e_segura_quem_grita() {
        let mut agc = Agc::new();
        let mut out = vec![];
        for _ in 0..100 {
            out = seno(0.02); // microfone baixo (~-37 dBFS)
            agc.process(&mut out, true);
        }
        let level = rms(&out);
        assert!(level > 0.08, "subiu para {level}");
        // Gritou de repente: não estoura
        let mut loud = seno(0.95);
        agc.process(&mut loud, true);
        assert!(loud.iter().all(|s| s.abs() <= 1.0));
        for _ in 0..20 {
            loud = seno(0.95);
            agc.process(&mut loud, true);
        }
        assert!(agc.gain() < 1.0, "desceu para {}", agc.gain());
        // Silêncio não ensina nada (o ganho não dispara no ruído)
        let g = agc.gain();
        let mut quiet = seno(0.001);
        agc.process(&mut quiet, false);
        assert_eq!(agc.gain(), g);
    }
}
