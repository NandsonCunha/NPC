//! Erros que a pessoa precisa ver: viram um aviso vermelho na tela e ficam anotados em
//! `npc-erros.log` (na pasta de dados do NPC), para mandar para quem for ajudar.
//!
//! Qualquer thread pode chamar [`report`]; a interface pega com [`take`].
//! O arquivo só tem a mensagem e a hora: nada de chaves, convites ou conteúdo de conversa.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// O arquivo não passa disto (quando enche, começa de novo).
const MAX_LOG_BYTES: u64 = 256 * 1024;
/// A mesma mensagem repetida neste intervalo não vira outro aviso (ex.: erro do microfone em loop).
const QUIET: Duration = Duration::from_secs(30);

struct State {
    pending: Vec<String>,
    recent: Vec<(String, Instant)>,
}

static STATE: Mutex<State> = Mutex::new(State { pending: Vec::new(), recent: Vec::new() });

pub fn log_path() -> PathBuf {
    npc_common::identity::data_dir().join("npc-erros.log")
}

/// Anota no arquivo (sempre) e manda para a tela (se não for repetido).
pub fn report(msg: impl Into<String>) {
    let msg = msg.into();
    eprintln!("Erro: {msg}");
    write_line(&msg);
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    s.recent.retain(|(_, t)| now.duration_since(*t) < QUIET);
    if s.recent.iter().any(|(m, _)| *m == msg) {
        return;
    }
    s.recent.push((msg.clone(), now));
    if s.pending.len() < 20 {
        s.pending.push(msg);
    }
}

/// Só anota no arquivo (para coisas que não valem um aviso na tela).
pub fn note(msg: impl AsRef<str>) {
    eprintln!("{}", msg.as_ref());
    write_line(msg.as_ref());
}

/// Erros novos desde a última vez.
pub fn take() -> Vec<String> {
    std::mem::take(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()).pending)
}

fn write_line(msg: &str) {
    // Testes e o modo demonstração nunca escrevem na pasta de dados de verdade
    let off = ["NPC_NO_ERROR_LOG", "NPC_DEMO", "NPC_SNAPSHOT"].iter().any(|v| std::env::var_os(v).is_some());
    if cfg!(test) || off {
        return;
    }
    let path = log_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
    let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES);
    let file = std::fs::OpenOptions::new().create(true).append(!too_big).write(true).truncate(too_big).open(&path);
    if let Ok(mut f) = file {
        let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "[{when}] v{} {msg}", env!("CARGO_PKG_VERSION"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repetido_nao_vira_outro_aviso() {
        take();
        report("microfone sumiu");
        report("microfone sumiu");
        report("outra coisa");
        assert_eq!(take(), vec!["microfone sumiu".to_string(), "outra coisa".to_string()]);
        assert!(take().is_empty());
    }
}
