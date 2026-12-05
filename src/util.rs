//! Utilidades puras: formato de texto, imágenes y timestamps.

use crate::model::{MediaKind, Presence};
use gtk4::glib;
use std::fs;
use std::io::Read;
use std::path::Path;

/// Cabecera máxima que se lee para validar/dimensionar una imagen. Evita cargar
/// fotos completas (varias decenas de MB) solo para conocer su tipo o tamaño.
const IMAGE_HEADER_BYTES: u64 = 256 * 1024;

fn read_header(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut header = Vec::with_capacity(4096);
    file.take(max_bytes).read_to_end(&mut header).ok()?;
    Some(header)
}

pub(crate) fn compute_initials(name: &str) -> String {
    let mut chars = Vec::new();
    for word in name.split_whitespace() {
        if let Some(ch) = word.chars().find(|c| c.is_alphanumeric()) {
            chars.push(ch.to_uppercase().next().unwrap_or(ch));
            if chars.len() == 2 {
                break;
            }
        }
    }
    if chars.is_empty() {
        "TG".to_string()
    } else {
        chars.into_iter().collect()
    }
}

pub(crate) fn pick_avatar_color_class(key: &str) -> String {
    let mut hash: u32 = 5381;
    for b in key.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(b as u32);
    }
    format!("avatar-color-{}", hash % 7)
}

pub(crate) fn is_renderable_image_file(path: &Path) -> bool {
    if let Some(bytes) = read_header(path, 12)
        && bytes.len() >= 12
    {
        let is_jpeg = bytes.starts_with(&[0xFF, 0xD8, 0xFF]);
        let is_png = bytes.starts_with(&[0x89, b'P', b'N', b'G']);
        let is_webp = &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP";
        return is_jpeg || is_png || is_webp;
    }
    false
}

pub(crate) fn read_image_dimensions(path: &Path) -> Option<(i32, i32)> {
    let bytes = read_header(path, IMAGE_HEADER_BYTES)?;
    if bytes.len() < 24 {
        return None;
    }

    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as i32;
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as i32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8 " && bytes.len() >= 30 {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as i32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as i32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        } else if chunk == b"VP8L" && bytes.len() >= 25 {
            let b0 = bytes[21] as u32;
            let b1 = bytes[22] as u32;
            let b2 = bytes[23] as u32;
            let b3 = bytes[24] as u32;
            let w = ((b0 | ((b1 & 0x3F) << 8)) + 1) as i32;
            let h = (((b1 >> 6) | (b2 << 2) | ((b3 & 0x0F) << 10)) + 1) as i32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        } else if chunk == b"VP8X" && bytes.len() >= 30 {
            let w = ((bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16))
                + 1) as i32;
            let h = ((bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16))
                + 1) as i32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }

    if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB
            );
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as i32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as i32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }

    None
}

pub(crate) fn compute_proportional_size(
    path: &Path,
    max_w: i32,
    max_h: i32,
    min_side: i32,
) -> (i32, i32) {
    let (orig_w, orig_h) = read_image_dimensions(path).unwrap_or((4, 5));
    let w = orig_w.max(1) as f64;
    let h = orig_h.max(1) as f64;
    let scale_w = (max_w as f64) / w;
    let scale_h = (max_h as f64) / h;
    let scale = scale_w.min(scale_h);
    let disp_w = ((w * scale).round() as i32).max(min_side);
    let disp_h = ((h * scale).round() as i32).max(min_side);
    (disp_w, disp_h)
}

/// Texto de presencia para el encabezado. No inventa «en línea» cuando el
/// protocolo oculta el estado.
pub(crate) fn format_presence(presence: Option<Presence>) -> String {
    match presence {
        Some(Presence::Online { .. }) => "en línea".to_string(),
        Some(Presence::Offline { at }) => {
            use jiff::Timestamp;
            use jiff::tz::TimeZone;
            match Timestamp::from_millisecond(at) {
                Ok(timestamp) => {
                    let local = timestamp.to_zoned(TimeZone::system());
                    format!(
                        "última conexión {:02}/{:02} {:02}:{:02}",
                        local.day(),
                        local.month(),
                        local.hour(),
                        local.minute()
                    )
                }
                Err(_) => "última conexión desconocida".to_string(),
            }
        }
        Some(Presence::Recently) => "visto recientemente".to_string(),
        Some(Presence::LastWeek) => "visto hace una semana".to_string(),
        Some(Presence::LastMonth) => "visto hace un mes".to_string(),
        Some(Presence::Unknown) | None => "última conexión oculta".to_string(),
    }
}

pub(crate) fn escape_and_autolink_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len() + 32);
    let mut rest = segment;

    while !rest.is_empty() {
        let pos_https = rest.find("https://");
        let pos_http = rest.find("http://");
        let pos_tme = rest.find("t.me/");

        let next_url_pos = [pos_https, pos_http, pos_tme].into_iter().flatten().min();

        if let Some(start) = next_url_pos {
            let before = &rest[..start];
            out.push_str(&glib::markup_escape_text(before));

            let after = &rest[start..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | ')' | ']'))
                .unwrap_or(after.len());
            let raw_url = &after[..end];
            let clean_url = raw_url.trim_end_matches(['.', ',', ';', ':']);
            let trailing = &raw_url[clean_url.len()..];

            let full_href = if clean_url.starts_with("t.me/") {
                format!("https://{}", clean_url)
            } else {
                clean_url.to_string()
            };

            let esc_href = glib::markup_escape_text(&full_href);
            let esc_label = glib::markup_escape_text(clean_url);
            out.push_str(&format!("<a href=\"{}\">{}</a>", esc_href, esc_label));
            out.push_str(&glib::markup_escape_text(trailing));

            rest = &after[end..];
        } else {
            out.push_str(&glib::markup_escape_text(rest));
            break;
        }
    }

    out
}

pub(crate) fn format_compact_count(n: i32) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(crate) fn single_line_preview(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(120));
    let mut last_was_space = false;
    for ch in raw.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' || ch == ' ' {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
        if out.len() >= 110 {
            break;
        }
    }
    out.trim().to_string()
}

/// Devuelve solo la hora (`HH:MM`) de una etiqueta `HH:MM · DD/MM/AA`.
pub(crate) fn short_list_time(meta_time: &str) -> String {
    if let Some((hhmm, _date)) = meta_time.split_once(" · ") {
        hhmm.to_string()
    } else {
        meta_time.to_string()
    }
}

/// Clasifica un archivo por su extensión para los adjuntos de los motores.
pub(crate) fn media_kind_from_path(path: &Path) -> MediaKind {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match extension.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" => MediaKind::Photo,
        "mp4" | "mov" | "mkv" | "webm" | "avi" => MediaKind::Video,
        "ogg" | "opus" => MediaKind::Voice,
        "mp3" | "m4a" | "aac" | "wav" | "flac" => MediaKind::Audio,
        _ => MediaKind::None,
    }
}
