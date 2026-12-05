//! Iconos de marca embebidos en el binario.
//!
//! Se usan los SVG oficiales de `clientes/` (fuentes en `clientes/LEEME.txt`). Al estar
//! incrustados con `include_bytes!`, la app no depende de archivos externos ni del loader
//! de SVG de gdk-pixbuf en tiempo de ejecución: GdkTexture los interpreta directamente.

use crate::backends::BackendKind;
use gtk4::Image;
use gtk4::gdk::Texture;
use gtk4::glib;

const WHATSAPP_SVG: &[u8] = include_bytes!("../clientes/whatsapp.svg");
const TELEGRAM_SVG: &[u8] = include_bytes!("../clientes/telegram.svg");
const SIGNAL_SVG: &[u8] = include_bytes!("../clientes/signal.svg");
const MESSENGER_SVG: &[u8] = include_bytes!("../clientes/messenger.svg");
const DISCORD_SVG: &[u8] = include_bytes!("../clientes/discord.svg");
const SILFO_SYMBOL_SVG: &[u8] = include_bytes!("../silfo-kit-v1/silfo-symbol.svg");

fn image_from_svg(bytes: &'static [u8], size: i32) -> Option<Image> {
    let texture = Texture::from_bytes(&glib::Bytes::from_static(bytes)).ok()?;
    let image = Image::new();
    image.set_paintable(Some(&texture));
    image.set_pixel_size(size);
    Some(image)
}

/// Devuelve el icono de un servicio. WhatsApp Business comparte el SVG de WhatsApp
/// mientras Meta no publica el suyo propio; se distingue por el CSS y el tooltip.
pub(crate) fn brand_icon_image(kind: BackendKind, size: i32) -> Option<Image> {
    let bytes = match kind {
        BackendKind::Telegram => TELEGRAM_SVG,
        BackendKind::Signal => SIGNAL_SVG,
        BackendKind::WhatsApp | BackendKind::WhatsAppBusiness => WHATSAPP_SVG,
        BackendKind::Messenger => MESSENGER_SVG,
        BackendKind::Discord => DISCORD_SVG,
        #[cfg(test)]
        BackendKind::Mock => SILFO_SYMBOL_SVG,
    };
    image_from_svg(bytes, size)
}

/// Marca de Silfo para el filtro «Todo».
pub(crate) fn silfo_symbol_image(size: i32) -> Option<Image> {
    image_from_svg(SILFO_SYMBOL_SVG, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todos_los_svg_estan_incrustados() {
        let svg_de = |kind| match kind {
            BackendKind::Telegram => TELEGRAM_SVG,
            BackendKind::Signal => SIGNAL_SVG,
            BackendKind::WhatsApp | BackendKind::WhatsAppBusiness => WHATSAPP_SVG,
            BackendKind::Messenger => MESSENGER_SVG,
            BackendKind::Discord => DISCORD_SVG,
            #[cfg(test)]
            BackendKind::Mock => SILFO_SYMBOL_SVG,
        };
        for kind in [
            BackendKind::Telegram,
            BackendKind::Signal,
            BackendKind::WhatsApp,
            BackendKind::WhatsAppBusiness,
            BackendKind::Messenger,
            BackendKind::Discord,
        ] {
            let svg = svg_de(kind);
            assert!(svg.starts_with(b"<?xml") || svg.starts_with(b"<svg"));
            assert!(
                windows(svg, b"<svg").next().is_some(),
                "falta el elemento svg de {:?}",
                kind
            );
        }
        assert!(windows(SILFO_SYMBOL_SVG, b"<svg").next().is_some());
    }

    fn windows<'a>(bytes: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
        (0..=bytes.len().saturating_sub(needle.len()))
            .filter(move |i| &bytes[*i..*i + needle.len()] == needle)
    }
}
