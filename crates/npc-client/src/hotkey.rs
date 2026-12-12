//! Aperte para falar: um atalho global, que funciona com o jogo em primeiro plano.
//!
//! O atalho é uma combinação de teclas (ex.: `Shift+V`) ou um botão lateral do mouse.
//! No Windows, uma thread confere o estado das teclas a cada 15 ms (`GetAsyncKeyState`) e
//! avisa o microfone por [`crate::voice::PTT_HELD`]. No Linux ainda não existe atalho global
//! (o Wayland não deixa um app ler o teclado fora da janela dele).

use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::voice::{PTT_HELD, PTT_ON};

/// Atalho padrão: Shift+V (o V é a tecla de rádio de muitos jogos; com Shift não atrapalha).
pub const DEFAULT: &str = "Shift+V";

/// O sistema deixa ler o teclado fora da janela?
pub const SUPPORTED: bool = cfg!(windows);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Shift,
    Ctrl,
    Alt,
    /// Letra (A-Z) ou número (0-9), sempre maiúscula.
    Char(char),
    /// F1..F24
    F(u8),
    Space,
    Tab,
    CapsLock,
    /// Botões laterais do mouse ("Voltar" e "Avançar").
    Mouse4,
    Mouse5,
}

impl Key {
    fn name(self) -> String {
        match self {
            Key::Shift => "Shift".into(),
            Key::Ctrl => "Ctrl".into(),
            Key::Alt => "Alt".into(),
            Key::Char(c) => c.to_string(),
            Key::F(n) => format!("F{n}"),
            Key::Space => "Espaço".into(),
            Key::Tab => "Tab".into(),
            Key::CapsLock => "CapsLock".into(),
            Key::Mouse4 => "Mouse4".into(),
            Key::Mouse5 => "Mouse5".into(),
        }
    }

    fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Some(match s.to_ascii_lowercase().as_str() {
            "shift" => Key::Shift,
            "ctrl" | "control" => Key::Ctrl,
            "alt" => Key::Alt,
            "espaço" | "espaco" | "space" => Key::Space,
            "tab" => Key::Tab,
            "capslock" => Key::CapsLock,
            "mouse4" => Key::Mouse4,
            "mouse5" => Key::Mouse5,
            l if l.len() > 1 && l.starts_with('f') => {
                let n: u8 = l[1..].parse().ok()?;
                (1..=24).contains(&n).then_some(Key::F(n))?
            }
            _ => {
                let mut it = s.chars();
                let c = it.next()?.to_ascii_uppercase();
                (it.next().is_none() && c.is_ascii_alphanumeric()).then_some(Key::Char(c))?
            }
        })
    }

    /// Tecla vinda da interface (`event.text` do Slint). Modificadores sozinhos não contam.
    fn from_slint(text: &str) -> Option<Self> {
        let mut it = text.chars();
        let c = it.next()?;
        if it.next().is_some() {
            return None;
        }
        Some(match c {
            ' ' => Key::Space,
            '\t' => Key::Tab,
            '\u{0014}' => Key::CapsLock,
            '\u{F704}'..='\u{F71B}' => Key::F((c as u32 - 0xF704 + 1) as u8),
            c if c.is_ascii_alphanumeric() => Key::Char(c.to_ascii_uppercase()),
            _ => return None,
        })
    }

    /// Código de tecla virtual do Windows.
    #[cfg(windows)]
    fn vk(self) -> i32 {
        match self {
            Key::Shift => 0x10,
            Key::Ctrl => 0x11,
            Key::Alt => 0x12,
            Key::Char(c) => c as i32,
            Key::F(n) => 0x70 + n as i32 - 1,
            Key::Space => 0x20,
            Key::Tab => 0x09,
            Key::CapsLock => 0x14,
            Key::Mouse4 => 0x05,
            Key::Mouse5 => 0x06,
        }
    }
}

/// Uma combinação: todas as teclas precisam estar apertadas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkey(Vec<Key>);

impl Hotkey {
    /// Lê `"Shift+V"`, `"Ctrl+Alt+F5"`, `"Mouse4"`...
    pub fn parse(s: &str) -> Option<Self> {
        let keys: Option<Vec<Key>> = s.split('+').map(Key::parse).collect();
        let keys = keys?;
        (!keys.is_empty() && keys.len() <= 4).then_some(Self(keys))
    }

    /// A partir do que a pessoa apertou na tela de escolher a tecla.
    pub fn from_slint(text: &str, shift: bool, ctrl: bool, alt: bool) -> Option<Self> {
        let key = Key::from_slint(text)?;
        let mut keys = vec![];
        if ctrl {
            keys.push(Key::Ctrl);
        }
        if alt {
            keys.push(Key::Alt);
        }
        if shift {
            keys.push(Key::Shift);
        }
        keys.push(key);
        Some(Self(keys))
    }

    /// Botão lateral do mouse (`back` = "Voltar", senão "Avançar").
    pub fn mouse(back: bool) -> Self {
        Self(vec![if back { Key::Mouse4 } else { Key::Mouse5 }])
    }

    #[cfg(windows)]
    fn held(&self) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        // Bit mais alto = tecla apertada agora
        self.0.iter().all(|k| unsafe { GetAsyncKeyState(k.vk()) } as u16 & 0x8000 != 0)
    }
}

impl std::fmt::Display for Hotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<String> = self.0.iter().map(|k| k.name()).collect();
        f.write_str(&names.join("+"))
    }
}

/// Atalho em uso (`None` = aperte para falar desligado).
static CURRENT: Mutex<Option<Hotkey>> = Mutex::new(None);

/// Liga/desliga o aperte para falar. Com ele ligado, o microfone só transmite com o atalho apertado.
pub fn set(hotkey: Option<Hotkey>) {
    PTT_ON.store(hotkey.is_some(), Ordering::Relaxed);
    if hotkey.is_none() {
        PTT_HELD.store(false, Ordering::Relaxed);
    }
    *CURRENT.lock().unwrap() = hotkey;
}

/// Começa a vigiar o atalho (uma vez, ao abrir o app).
pub fn start_watcher() {
    #[cfg(windows)]
    std::thread::Builder::new()
        .name("npc-atalho".into())
        .spawn(|| {
            loop {
                let current = CURRENT.lock().unwrap().clone();
                match current {
                    Some(h) => {
                        PTT_HELD.store(h.held(), Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    None => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        })
        .expect("não consegui criar a thread do atalho");
    #[cfg(not(windows))]
    let _ = Duration::ZERO;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_e_escreve_atalhos() {
        let h = Hotkey::parse(DEFAULT).unwrap();
        assert_eq!(h, Hotkey(vec![Key::Shift, Key::Char('V')]));
        assert_eq!(h.to_string(), "Shift+V");
        assert_eq!(Hotkey::parse("ctrl+alt+f5").unwrap().to_string(), "Ctrl+Alt+F5");
        assert_eq!(Hotkey::parse("Mouse4").unwrap(), Hotkey::mouse(true));
        assert_eq!(Hotkey::parse("Espaço").unwrap().to_string(), "Espaço");
        assert!(Hotkey::parse("").is_none());
        assert!(Hotkey::parse("Shift+Ç").is_none());
        assert!(Hotkey::parse("F99").is_none());
    }

    #[test]
    fn tecla_vinda_da_interface() {
        assert_eq!(Hotkey::from_slint("v", true, false, false).unwrap().to_string(), "Shift+V");
        assert_eq!(Hotkey::from_slint("\u{F704}", false, true, false).unwrap().to_string(), "Ctrl+F1");
        assert_eq!(Hotkey::from_slint(" ", false, false, false).unwrap().to_string(), "Espaço");
        // Só um modificador (ex.: apertou Shift sozinho) não vira atalho
        assert!(Hotkey::from_slint("\u{0010}", true, false, false).is_none());
        assert!(Hotkey::from_slint("\u{001b}", false, false, false).is_none(), "Esc cancela");
    }
}
