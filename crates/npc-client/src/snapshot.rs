//! Ferramenta de desenvolvimento: renderiza a interface fora da tela e salva
//! num arquivo PPM, sem abrir janela. Uso:
//!   NPC_SNAPSHOT=saida.ppm NPC_DEMO=server,voice npc-client

use std::io::Write;
use std::rc::Rc;

use slint::PhysicalSize;
use slint::Rgb8Pixel;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};

struct SnapshotPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for SnapshotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
}

pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 800;

/// Precisa ser chamado antes de criar qualquer componente Slint.
pub fn install() -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SnapshotPlatform { window: window.clone() }))
        .expect("plataforma já definida");
    window.set_size(PhysicalSize::new(WIDTH, HEIGHT));
    window
}

pub fn render_to_file(window: &MinimalSoftwareWindow, path: &str) -> std::io::Result<()> {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let mut buf = vec![Rgb8Pixel { r: 0, g: 0, b: 0 }; w * h];
    // Dois passes para o layout assentar (ex.: rolagem automática do chat)
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut buf, w);
        });
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(f, "P6\n{w} {h}\n255\n")?;
    for p in &buf {
        f.write_all(&[p.r, p.g, p.b])?;
    }
    Ok(())
}
