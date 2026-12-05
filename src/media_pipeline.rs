//! Pipeline de descarga multimedia compartido por todos los motores.
//!
//! Ningún motor escribe directamente en el archivo final: primero se descarga a
//! `<archivo>.part`, se valida que no esté vacío y solo entonces se renombra. Así un
//! timeout o una desconexión no deja archivos truncados que bloqueen reintentos.
//! El módulo no conoce MTProto ni Signal: solo rutas y bytes.

use std::fs;
use std::path::{Path, PathBuf};

/// Descargas simultáneas máximas al reconstruir un historial.
pub(crate) const DOWNLOAD_CONCURRENCY: usize = 3;

/// Tamaño mínimo aceptable para publicar un archivo descargado.
pub(crate) const MIN_PUBLISHED_BYTES: u64 = 16;

/// Ruta temporal de descarga (`foto.jpg` → `foto.jpg.part`).
pub(crate) fn part_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_else(|| "media".into());
    name.push(".part");
    final_path.with_file_name(name)
}

/// Descargas de un mismo archivo en curso. Evita que dos tareas escriban el
/// mismo `.part` y se pisen entre sí.
pub(crate) struct DownloadClaim {
    path: PathBuf,
}

impl Drop for DownloadClaim {
    fn drop(&mut self) {
        crate::media_pipeline::release_download(&self.path);
    }
}

fn inflight_downloads() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static INFLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    INFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Marca un archivo como «descargándose». Devuelve `None` si ya había otra
/// descarga activa para la misma ruta.
pub(crate) fn claim_download(path: &Path) -> Option<DownloadClaim> {
    let mut inflight = inflight_downloads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !inflight.insert(path.to_path_buf()) {
        return None;
    }
    Some(DownloadClaim {
        path: path.to_path_buf(),
    })
}

pub(crate) fn release_download(path: &Path) {
    inflight_downloads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(path);
}

pub(crate) fn download_semaphore() -> &'static tokio::sync::Semaphore {
    static SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(DOWNLOAD_CONCURRENCY))
}

/// Publica el archivo temporal solo si terminó la descarga y tiene contenido real.
///
/// Devuelve `true` cuando el archivo final existe y es utilizable. Si algo falla,
/// elimina el `.part` para que el siguiente intento empiece limpio.
pub(crate) fn finalize_download(part: &Path, final_path: &Path) -> bool {
    let ready = fs::metadata(part)
        .map(|meta| meta.is_file() && meta.len() >= MIN_PUBLISHED_BYTES)
        .unwrap_or(false);
    if !ready {
        let _ = fs::remove_file(part);
        return false;
    }
    if fs::rename(part, final_path).is_err() {
        let _ = fs::remove_file(part);
        let _ = fs::remove_file(final_path);
        return false;
    }
    true
}

/// Valida la cabecera de una imagen ya publicada (JPEG/PNG/WebP).
pub(crate) fn has_image_header(path: &Path) -> bool {
    crate::util::is_renderable_image_file(path)
}

/// Publica una descarga de imagen solo si el resultado tiene cabecera válida.
///
/// Un archivo con tamaño suficiente pero sin cabecera (por ejemplo, una página
/// de error HTML guardada como `.jpg`) no debe ocupar la ruta final: el visor
/// fallaría para siempre porque `exists()` seguiría siendo cierto.
pub(crate) fn finalize_image_download(part: &Path, final_path: &Path) -> bool {
    if !finalize_download(part, final_path) {
        return false;
    }
    if has_image_header(final_path) {
        return true;
    }
    let _ = fs::remove_file(final_path);
    false
}

/// Considera utilizable un archivo ya cacheado. Las imágenes exigen cabecera
/// renderizable; el resto solo un tamaño mínimo. Un archivo inválido se elimina
/// junto con su `.part` para que el siguiente intento empiece limpio.
pub(crate) fn cached_media_is_valid(path: &Path, is_image: bool) -> bool {
    let valid = fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() >= MIN_PUBLISHED_BYTES)
        .unwrap_or(false)
        && (!is_image || has_image_header(path));
    if !valid && path.exists() {
        remove_cached_file(path);
    }
    valid
}

/// Borra un archivo de caché y su `.part` asociado, ignorando errores.
pub(crate) fn remove_cached_file(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(part_path(path));
}

/// Mantiene la caché de multimedia acotada por tamaño. Elimina primero los
/// archivos usados menos recientemente (mtime) y también `.part` huérfanos.
/// Devuelve los bytes liberados.
pub(crate) fn prune_media_cache(dir: &Path, max_bytes: u64) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            let modified = metadata.modified().ok()?;
            Some((path, metadata.len(), modified))
        })
        .collect();

    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= max_bytes {
        return 0;
    }

    files.sort_by_key(|(_, _, modified)| *modified);
    let mut freed = 0u64;
    for (path, size, _) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            freed += size;
        }
    }
    freed
}

/// Suma el tamaño de los archivos de un directorio de caché y, por separado,
/// el de los `.part` huérfanos. No sigue subdirectorios.
pub(crate) fn dir_usage(dir: &Path) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut parts = 0u64;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if entry.path().extension().is_some_and(|ext| ext == "part") {
            parts = parts.saturating_add(metadata.len());
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    (total, parts)
}

/// Borra todos los archivos de un directorio de caché (incluidos `.part`).
/// Devuelve los bytes liberados.
pub(crate) fn clear_cache_dir(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() && fs::remove_file(&path).is_ok() {
            freed = freed.saturating_add(metadata.len());
        }
    }
    freed
}

/// Nombre legible de un adjunto a partir de su ruta final.
pub(crate) fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string())
}

/// Peso legible (`42,8 MB`) con coma decimal, como el cliente oficial.
pub(crate) fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB).replace('.', ",")
    } else if value >= MB {
        format!("{:.1} MB", value / MB).replace('.', ",")
    } else if value >= KB {
        format!("{:.1} KB", value / KB).replace('.', ",")
    } else {
        format!("{bytes} B")
    }
}

/// Formatea una duración en milisegundos como `MM:SS` (o `H:MM:SS` si hace falta).
pub(crate) fn format_duration_ms(ms: i64) -> String {
    let total_seconds = (ms.max(0) / 1000) as u64;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_ruta_temporal_conserva_la_extension_original() {
        let path = Path::new("/tmp/foto.jpg");
        assert_eq!(part_path(path), Path::new("/tmp/foto.jpg.part"));
    }

    #[test]
    fn un_archivo_vacio_no_se_publica_y_el_part_se_limpia() {
        let dir = std::env::temp_dir().join(format!("silfo-pipeline-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let part = dir.join("empty.jpg.part");
        let final_path = dir.join("empty.jpg");
        fs::write(&part, b"").unwrap();

        assert!(!finalize_download(&part, &final_path));
        assert!(!part.exists());
        assert!(!final_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn un_archivo_con_contenido_se_renombra_a_su_ruta_final() {
        let dir = std::env::temp_dir().join(format!("silfo-pipeline-ok-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let part = dir.join("ok.bin.part");
        let final_path = dir.join("ok.bin");
        fs::write(&part, vec![7u8; 32]).unwrap();

        assert!(finalize_download(&part, &final_path));
        assert!(!part.exists());
        assert_eq!(fs::metadata(&final_path).unwrap().len(), 32);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn una_imagen_sin_cabecera_no_se_publica_y_se_elimina() {
        let dir = std::env::temp_dir().join(format!("silfo-img-bad-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let part = dir.join("bad.jpg.part");
        let final_path = dir.join("bad.jpg");
        fs::write(&part, b"<html>error</html>").unwrap();

        assert!(!finalize_image_download(&part, &final_path));
        assert!(!part.exists());
        assert!(!final_path.exists());

        let good_part = dir.join("good.jpg.part");
        let good_final = dir.join("good.jpg");
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend_from_slice(&[0u8; 24]);
        fs::write(&good_part, bytes).unwrap();
        assert!(finalize_image_download(&good_part, &good_final));
        assert!(good_final.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn un_cache_invalido_se_descarta_y_el_valido_se_conserva() {
        let dir = std::env::temp_dir().join(format!("silfo-cache-valid-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let empty = dir.join("empty.jpg");
        fs::write(&empty, b"").unwrap();
        assert!(!cached_media_is_valid(&empty, true));
        assert!(!empty.exists());

        let binary = dir.join("clip.mp4");
        fs::write(&binary, vec![3u8; 32]).unwrap();
        assert!(cached_media_is_valid(&binary, false));

        let fake_image = dir.join("fake.webp");
        fs::write(&fake_image, vec![9u8; 32]).unwrap();
        assert!(!cached_media_is_valid(&fake_image, true));
        assert!(!fake_image.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_uso_de_cache_separa_temporales_y_la_limpieza_lo_borra_todo() {
        let dir = std::env::temp_dir().join(format!("silfo-cache-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("uno.jpg"), vec![1u8; 100]).unwrap();
        fs::write(dir.join("dos.mp4"), vec![2u8; 50]).unwrap();
        fs::write(dir.join("tres.jpg.part"), vec![3u8; 10]).unwrap();

        let (total, parts) = dir_usage(&dir);
        assert_eq!(total, 150);
        assert_eq!(parts, 10);

        let freed = clear_cache_dir(&dir);
        assert_eq!(freed, 160);
        let (remaining, remaining_parts) = dir_usage(&dir);
        assert_eq!(remaining, 0);
        assert_eq!(remaining_parts, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pesos_y_duraciones_se_muestran_como_el_cliente() {
        assert_eq!(human_size(42_800_000), "40,8 MB");
        assert_eq!(human_size(900), "900 B");
        assert_eq!(format_duration_ms(0), "00:00");
        assert_eq!(format_duration_ms(61_000), "01:01");
        assert_eq!(format_duration_ms(3_661_000), "1:01:01");
    }

    #[test]
    fn la_cache_se_poda_hasta_el_limite_configurado() {
        let dir = std::env::temp_dir().join(format!("silfo-cache-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for index in 0..3 {
            fs::write(dir.join(format!("media-{index}.bin")), vec![7u8; 100]).unwrap();
        }

        let freed = prune_media_cache(&dir, 150);
        let remaining: u64 = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum();

        assert!(freed >= 150, "debe liberar al menos lo que sobra");
        assert!(remaining <= 150, "la caché no puede superar el límite");
        let _ = fs::remove_dir_all(&dir);
    }
}
