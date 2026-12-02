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
}
