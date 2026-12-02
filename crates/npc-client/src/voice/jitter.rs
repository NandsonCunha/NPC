//! O áudio de uma pessoa: guarda os pacotes que chegam (fora de ordem, atrasados ou perdidos)
//! e entrega um quadro de 20 ms por vez, na ordem certa.

use std::collections::HashMap;

use super::dsp::{FRAME, RATE, rms};

/// Espera 2 pacotes (40 ms) antes de começar a tocar: absorve a variação da rede.
const PREBUFFER: usize = 2;
/// Mais que isso acumulado (200 ms) = atraso demais: pula para perto do fim.
const MAX_BACKLOG: usize = 10;
/// Quadros seguidos sem nada chegando = a pessoa parou de falar.
const END_OF_SPEECH: u32 = 4;

/// `a` vem antes de `b`? (com o contador de 16 bits dando a volta)
fn before(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

pub struct PeerStream {
    decoder: opus::Decoder,
    packets: HashMap<u16, Vec<u8>>,
    next: Option<u16>,
    missing: u32,
    /// Nível do último quadro tocado (para a bolinha de "falando").
    pub level: f32,
    /// Volume desta pessoa (1.0 = normal).
    pub volume: f32,
}

impl PeerStream {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            decoder: opus::Decoder::new(RATE, opus::Channels::Mono)?,
            packets: HashMap::new(),
            next: None,
            missing: 0,
            level: 0.0,
            volume: 1.0,
        })
    }

    pub fn push(&mut self, seq: u16, opus: &[u8]) {
        if let Some(n) = self.next
            && before(seq, n)
        {
            return; // chegou atrasado demais: já passou a vez dele
        }
        self.packets.insert(seq, opus.to_vec());
    }

    fn oldest(&self) -> Option<u16> {
        let any = *self.packets.keys().next()?;
        self.packets.keys().copied().min_by_key(|s| s.wrapping_sub(any) as i16)
    }

    /// Preenche `out` com o próximo quadro. `false` = esta pessoa está em silêncio.
    pub fn pop(&mut self, out: &mut [f32; FRAME]) -> bool {
        if self.next.is_none() {
            if self.packets.len() < PREBUFFER {
                self.level = 0.0;
                return false;
            }
            self.next = self.oldest();
        }
        // Atraso acumulado: descarta o mais antigo até sobrar pouco
        if self.packets.len() > MAX_BACKLOG {
            while self.packets.len() > PREBUFFER {
                let Some(o) = self.oldest() else { break };
                self.packets.remove(&o);
            }
            self.next = self.oldest();
        }
        let Some(n) = self.next else { return false };
        let ok = match self.packets.remove(&n) {
            Some(data) => {
                self.missing = 0;
                self.decoder.decode_float(&data, out, false).is_ok()
            }
            None => {
                self.missing += 1;
                if self.missing > END_OF_SPEECH && self.packets.is_empty() {
                    // Fim da fala: volta a esperar o próximo trecho
                    self.next = None;
                    self.missing = 0;
                    self.level = 0.0;
                    return false;
                }
                // Pacote perdido: o Opus "inventa" um pedaço parecido (concealment)
                self.decoder.decode_float(&[], out, false).is_ok()
            }
        };
        self.next = Some(n.wrapping_add(1));
        if !ok {
            out.fill(0.0);
        }
        if self.volume != 1.0 {
            out.iter_mut().for_each(|s| *s *= self.volume);
        }
        self.level = rms(out);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(phase: &mut f32) -> [f32; FRAME] {
        let mut f = [0.0; FRAME];
        for s in &mut f {
            *s = (*phase).sin() * 0.3;
            *phase += 2.0 * std::f32::consts::PI * 440.0 / RATE as f32;
        }
        f
    }

    fn encoder() -> opus::Encoder {
        opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip).unwrap()
    }

    #[test]
    fn toca_em_ordem_mesmo_chegando_fora_de_ordem() {
        let mut enc = encoder();
        let mut phase = 0.0;
        let packets: Vec<Vec<u8>> = (0..6).map(|_| enc.encode_vec_float(&tone(&mut phase), 400).unwrap()).collect();
        let mut p = PeerStream::new().unwrap();
        let mut out = [0.0; FRAME];
        // Chega 1 só: ainda esperando o pré-buffer
        p.push(0, &packets[0]);
        assert!(!p.pop(&mut out));
        // Chegam fora de ordem
        for i in [2, 1, 3, 5, 4] {
            p.push(i, &packets[i as usize]);
        }
        for _ in 0..6 {
            assert!(p.pop(&mut out));
        }
        assert!(p.level > 0.05, "tem som: {}", p.level);
        // Pacote velho que chega depois é ignorado
        p.push(2, &packets[2]);
        assert!(p.packets.is_empty());
    }

    #[test]
    fn perda_e_fim_da_fala() {
        let mut enc = encoder();
        let mut phase = 0.0;
        let mut p = PeerStream::new().unwrap();
        let mut out = [0.0; FRAME];
        for i in [0u16, 1, 3] {
            // o 2 se perdeu
            p.push(i, &enc.encode_vec_float(&tone(&mut phase), 400).unwrap());
        }
        assert!(p.pop(&mut out)); // 0
        assert!(p.pop(&mut out)); // 1
        assert!(p.pop(&mut out)); // 2: inventado pelo Opus
        assert!(p.pop(&mut out)); // 3
        // Nada mais chega: segura alguns quadros e depois considera silêncio
        let mut silent = 0;
        for _ in 0..10 {
            if !p.pop(&mut out) {
                silent += 1;
            }
        }
        assert!(silent > 0);
        assert_eq!(p.level, 0.0);
    }

    #[test]
    fn contador_que_da_a_volta() {
        assert!(before(65535, 0));
        assert!(!before(0, 65535));
        let mut enc = encoder();
        let mut phase = 0.0;
        let mut p = PeerStream::new().unwrap();
        for s in [65534u16, 65535, 0, 1] {
            p.push(s, &enc.encode_vec_float(&tone(&mut phase), 400).unwrap());
        }
        let mut out = [0.0; FRAME];
        assert!(p.pop(&mut out));
        assert_eq!(p.next, Some(65535));
    }
}
