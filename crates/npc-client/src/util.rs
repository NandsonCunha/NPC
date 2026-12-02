//! Pequenas funções usadas em vários lugares da interface.

use slint::Color;

pub fn rgb(hex: u32) -> Color {
    Color::from_rgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(1).collect::<String>().to_uppercase(),
        [a, b, ..] => format!("{}{}", a.chars().next().unwrap(), b.chars().next().unwrap()).to_uppercase(),
    }
}

/// "marina" → "Marina"
pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Cor padrão do meu avatar.
pub const ME_COLOR: u32 = 0x7aa2f7;

/// Paleta Tokyo Night para os avatares dos outros.
const PALETTE: [u32; 8] = [0x7aa2f7, 0xbb9af7, 0x73daca, 0x9ece6a, 0xe0af68, 0xff9e64, 0xf7768e, 0x2ac3de];

/// Cor fixa para cada pessoa, a partir da chave pública (a mesma em qualquer PC).
pub fn color_for(key: &npc_common::PublicKey) -> Color {
    let i = key.0.iter().fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(*b as usize));
    rgb(PALETTE[i % PALETTE.len()])
}

/// Unix ms → "14:32", "ontem 14:32" ou "28/11 14:32".
pub fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(t) = Local.timestamp_millis_opt(ms).single() else { return String::new() };
    let today = Local::now().date_naive();
    let d = t.date_naive();
    if d == today {
        t.format("%H:%M").to_string()
    } else if Some(d) == today.pred_opt() {
        t.format("ontem %H:%M").to_string()
    } else {
        t.format("%d/%m %H:%M").to_string()
    }
}
