//! Lógica pura del acceso por QR de Telegram.
//!
//! El protocolo no permite evitar por completo el `api_id`/`api_hash`: son credenciales
//! de la aplicación MTProto. Lo que sí evitamos es pedírselas al usuario en la interfaz.
//! Esta capa solo transforma el token que entrega Telegram en el QR y calcula su vigencia;
//! no contiene GTK ni red, así que se puede probar sin inicializar la UI.

use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use qrcode::QrCode;
use qrcode::render::svg;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Contenido listo para mostrar en la tarjeta de acceso.
pub(crate) struct QrPayload {
    /// URI que codifica el QR, en el formato que espera la app oficial de Telegram.
    pub(crate) url: String,
    /// SVG ya renderizado, con la paleta de Silfo.
    pub(crate) svg: String,
    /// Segundos que faltan para que Telegram renueve el token.
    pub(crate) valid_for: u64,
}

/// Convierte un `auth.loginToken.token` en un QR con instrucciones de vencimiento.
pub(crate) fn qr_payload(token: &[u8], expires_unix: i32) -> Result<QrPayload, String> {
    let encoded = BASE64_URL_SAFE_NO_PAD.encode(token);
    let url = format!("tg://login?token={encoded}");
    let svg = render_qr_svg(&url)?;

    Ok(QrPayload {
        url,
        svg,
        valid_for: seconds_until(expires_unix),
    })
}

/// Renderiza cualquier contenido (por ejemplo, un `sgnl://linkdevice?...`) con la
/// misma paleta que los QR de Telegram. Los motores que no generan tokens propios,
/// como Signal, reutilizan esta función.
pub(crate) fn render_qr_svg(content: &str) -> Result<String, String> {
    let code = QrCode::new(content.as_bytes())
        .map_err(|e| format!("No se pudo generar el código QR: {e}"))?;
    Ok(code
        .render::<svg::Color>()
        .dark_color(svg::Color("#080A1C"))
        .light_color(svg::Color("#FFFFFF"))
        .min_dimensions(256, 256)
        .build())
}

/// `expires` es una marca de tiempo Unix, no una duración. Nunca devolvemos cero para
/// que la interfaz tenga un intervalo de renovación coherente incluso si hay deriva de reloj.
pub(crate) fn seconds_until(expires_unix: i32) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    (expires_unix as i64 - now).clamp(1, 300) as u64
}

/// Intervalo de seguridad para renovar antes de que el servidor caduque el token.
pub(crate) fn refresh_delay(valid_for: u64) -> Duration {
    Duration::from_secs(valid_for.saturating_sub(3).max(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_uri_del_qr_usa_base64url_sin_relleno() {
        let payload = qr_payload(&[0xfb, 0xff, 0x01], 0).unwrap();
        assert_eq!(payload.url, "tg://login?token=-_8B");
        assert!(
            !payload
                .url
                .trim_start_matches("tg://login?token=")
                .contains('=')
        );
    }

    #[test]
    fn el_svg_lleva_la_paleta_de_silfo() {
        let payload = qr_payload(b"token-de-prueba", 0).unwrap();
        assert!(payload.svg.starts_with("<?xml"));
        assert!(payload.svg.contains("<svg"));
        assert!(payload.svg.contains("fill=\"#080A1C\""));
        assert!(payload.svg.contains("fill=\"#FFFFFF\""));
    }

    #[test]
    fn el_vencimiento_nunca_es_cero_y_se_renueva_antes() {
        assert_eq!(seconds_until(i32::MIN), 1);
        assert_eq!(seconds_until(i32::MAX), 300);
        assert_eq!(refresh_delay(1), Duration::from_secs(2));
        assert_eq!(refresh_delay(30), Duration::from_secs(27));
    }
}
