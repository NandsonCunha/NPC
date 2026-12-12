//! Imagens do chat.
//!
//! - Antes de enviar, o app reduz a imagem (no máximo 1280 px) e grava em JPEG até caber
//!   em `MAX_IMAGE_BYTES`. O host só guarda o arquivo pronto.
//! - As recebidas ficam em `<dados>/images/<identificador>.jpg`, com uma miniatura ao lado
//!   (`<identificador>.t.jpg`) para o chat abrir rápido mesmo em PC fraco.
//! - O cache deste PC fica em até `MAX_CACHE_BYTES`; passou disso, as mais antigas saem.

use std::path::PathBuf;

use image::{DynamicImage, GenericImageView, imageops::FilterType};
use npc_common::identity::data_dir;
use npc_common::protocol::{MAX_IMAGE_BYTES, MAX_IMAGE_SIDE, image_id};

/// Lado maior da miniatura mostrada no chat.
pub const THUMB_SIDE: u32 = 400;
/// Espaço das imagens guardadas neste PC.
pub const MAX_CACHE_BYTES: u64 = 500 * 1024 * 1024;

fn dir() -> PathBuf {
    data_dir().join("images")
}

fn path(id: &[u8; 8]) -> PathBuf {
    dir().join(format!("{}.jpg", hex::encode(id)))
}

fn thumb_path(id: &[u8; 8]) -> PathBuf {
    dir().join(format!("{}.t.jpg", hex::encode(id)))
}

/// Imagem pronta para enviar.
pub struct Prepared {
    pub jpeg: Vec<u8>,
    pub width: u16,
    pub height: u16,
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    // JPEG não tem transparência: o fundo transparente vira branco
    let rgb = if img.color().has_alpha() {
        let rgba = img.to_rgba8();
        let mut bg = image::RgbImage::from_pixel(rgba.width(), rgba.height(), image::Rgb([255, 255, 255]));
        for (x, y, p) in rgba.enumerate_pixels() {
            let a = p[3] as u32;
            let mix = |c: u8| ((c as u32 * a + 255 * (255 - a)) / 255) as u8;
            bg.put_pixel(x, y, image::Rgb([mix(p[0]), mix(p[1]), mix(p[2])]));
        }
        bg
    } else {
        img.to_rgb8()
    };
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
    Ok(out)
}

/// Prepara uma imagem escolhida para enviar: reduz e comprime até caber no limite.
/// Demora um pouco em imagem grande: rode fora da interface.
pub fn prepare(bytes: &[u8]) -> anyhow::Result<Prepared> {
    let img = image::load_from_memory(bytes).map_err(|_| anyhow::anyhow!("não consegui abrir essa imagem"))?;
    for (side, quality) in [(MAX_IMAGE_SIDE as u32, 82), (MAX_IMAGE_SIDE as u32, 70), (1024, 70), (800, 65), (640, 60)]
    {
        let small = if img.width() > side || img.height() > side {
            img.resize(side, side, FilterType::Triangle)
        } else {
            img.clone()
        };
        let jpeg = encode_jpeg(&small, quality)?;
        if jpeg.len() <= MAX_IMAGE_BYTES {
            let (w, h) = small.dimensions();
            return Ok(Prepared { jpeg, width: w.max(1) as u16, height: h.max(1) as u16 });
        }
    }
    anyhow::bail!("imagem complexa demais, não coube no limite")
}

/// Já tenho essa imagem neste PC?
pub fn has(id: &[u8; 8]) -> bool {
    path(id).exists()
}

/// Guarda uma imagem (recebida ou enviada por mim) e cria a miniatura.
pub fn store(jpeg: &[u8]) -> anyhow::Result<[u8; 8]> {
    anyhow::ensure!(jpeg.len() <= MAX_IMAGE_BYTES && jpeg.starts_with(&[0xFF, 0xD8, 0xFF]), "imagem inválida");
    let id = image_id(jpeg);
    if has(&id) {
        return Ok(id);
    }
    std::fs::create_dir_all(dir())?;
    let img = image::load_from_memory(jpeg)?;
    let thumb = if img.width() > THUMB_SIDE || img.height() > THUMB_SIDE {
        img.resize(THUMB_SIDE, THUMB_SIDE, FilterType::Triangle)
    } else {
        img
    };
    std::fs::write(thumb_path(&id), encode_jpeg(&thumb, 80)?)?;
    std::fs::write(path(&id), jpeg)?;
    Ok(id)
}

/// A imagem inteira (para abrir grande ou salvar).
pub fn load(id: &[u8; 8]) -> Option<Vec<u8>> {
    std::fs::read(path(id)).ok()
}

/// A miniatura (para o chat).
pub fn load_thumb(id: &[u8; 8]) -> Option<Vec<u8>> {
    std::fs::read(thumb_path(id)).ok()
}

/// Tira uma imagem deste PC (a mensagem foi apagada).
pub fn forget(id: &[u8; 8]) {
    let _ = std::fs::remove_file(path(id));
    let _ = std::fs::remove_file(thumb_path(id));
}

/// Mantém o cache dentro de `max` bytes, apagando as imagens mais antigas.
pub fn prune(max: u64) {
    let Ok(rd) = std::fs::read_dir(dir()) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max {
        return;
    }
    files.sort_by_key(|f| f.0);
    for (_, len, p) in files {
        if total <= max {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imagem_grande_fica_pequena() {
        // Ruído colorido: o pior caso para o JPEG
        let mut img = image::RgbImage::new(3000, 2000);
        let mut x: u32 = 1;
        for p in img.pixels_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *p = image::Rgb([x as u8, (x >> 8) as u8, (x >> 16) as u8]);
        }
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let p = prepare(png.get_ref()).unwrap();
        assert!(p.jpeg.len() <= MAX_IMAGE_BYTES, "{} bytes", p.jpeg.len());
        assert!(p.width <= MAX_IMAGE_SIDE && p.height <= MAX_IMAGE_SIDE);
        // Mantém a proporção
        assert!((p.width as f32 / p.height as f32 - 1.5).abs() < 0.02, "{}x{}", p.width, p.height);
    }

    #[test]
    fn imagem_pequena_nao_aumenta() {
        let img = image::RgbaImage::from_pixel(50, 30, image::Rgba([10, 20, 30, 128]));
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let p = prepare(png.get_ref()).unwrap();
        assert_eq!((p.width, p.height), (50, 30));
        assert!(p.jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
    }
}
