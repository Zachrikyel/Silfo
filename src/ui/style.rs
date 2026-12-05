//! Estilos, dimensiones y recursos visuales compartidos por ambos modos de UI.

use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, CssProvider, Image, Label, Orientation, Overflow, Widget, gdk, glib,
};
use std::path::Path;

use crate::util::is_renderable_image_file;

// Dimensiones base para Modo Burbuja y colisiones con bordes de pantalla
pub(crate) const MASTER_SIZE: i32 = 64;
pub(crate) const CHAT_BUBBLE_SIZE: i32 = 54;
pub(crate) const STRIP_SPACING: i32 = 8;
pub(crate) const DOCK_SPACING: i32 = 10;
pub(crate) const ROOT_SPACING: i32 = 10;
pub(crate) const EDGE_SAFETY_MARGIN: i32 = 20;
pub(crate) const RESIZE_BORDER: f64 = 14.0;

// Paleta de reacciones bajo demanda estilo Telegram Desktop
pub(crate) const TELEGRAM_REACTION_EMOJIS: [&str; 16] = [
    "👍", "❤️", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🎉", "🤩", "🙏", "💯", "🤣", "⚡", "😢",
];

/// Icono de Silfo embebido desde el kit de identidad (`silfo-kit-v1/png`).
/// Se incluye en el binario para que la app no dependa de archivos externos en ejecución.
pub(crate) const SILFO_ICON_PNG: &[u8] =
    include_bytes!("../../silfo-kit-v1/png/silfo-icon-256.png");

/// Construye el icono de Silfo a partir del PNG del kit. Devuelve `None` si los bytes
/// embebidos no se pueden decodificar (no debería ocurrir, pero evita un pánico).
pub(crate) fn silfo_icon_image(size: i32) -> Option<Image> {
    use gtk4::gio::MemoryInputStream;

    let bytes = glib::Bytes::from_static(SILFO_ICON_PNG);
    let stream = MemoryInputStream::from_bytes(&bytes);
    let pixbuf = gdk_pixbuf::Pixbuf::from_stream(&stream, None::<&gtk4::gio::Cancellable>).ok()?;
    let image = Image::from_pixbuf(Some(&pixbuf));
    image.set_pixel_size(size);
    Some(image)
}

pub(crate) fn build_avatar_widget(
    initials: &str,
    color_class: &str,
    avatar_path: Option<&Path>,
    size: i32,
) -> Widget {
    if let Some(path) = avatar_path
        && is_renderable_image_file(path)
    {
        let frame = GtkBox::new(Orientation::Vertical, 0);
        frame.add_css_class("avatar-photo-frame");
        frame.set_size_request(size, size);
        frame.set_valign(Align::Center);
        frame.set_halign(Align::Center);
        frame.set_overflow(Overflow::Hidden);

        let img = Image::from_file(path);
        img.set_pixel_size(size);
        frame.append(&img);
        return frame.upcast::<Widget>();
    }

    let lbl = Label::new(Some(initials));
    lbl.add_css_class("contact-avatar");
    lbl.add_css_class(color_class);
    lbl.set_size_request(size, size);
    lbl.set_valign(Align::Center);
    lbl.set_halign(Align::Center);
    lbl.upcast::<Widget>()
}

pub(crate) fn load_css() {
    let provider = CssProvider::new();
    provider.load_from_data(
        r#"
        /* Paleta tonal Material 3 (esquema oscuro) para superficies multimedia. */
        @define-color md_primary #d0bcff;
        @define-color md_on_primary #381e72;
        @define-color md_primary_container #4f378b;
        @define-color md_on_primary_container #ead8ff;
        @define-color md_tertiary #efb8c8;
        @define-color md_on_tertiary #492532;
        @define-color md_tertiary_container #633b48;
        @define-color md_surface #141218;
        @define-color md_surface_container #211f26;
        @define-color md_surface_container_high #2b2930;
        @define-color md_surface_container_highest #36343b;
        @define-color md_on_surface #e6e0e9;
        @define-color md_on_surface_variant #cac4d0;
        @define-color md_outline #938f99;
        @define-color md_outline_variant #49454f;
        @define-color md_error #f2b8b5;
        @define-color md_error_container #8c1d18;

        window.bubble-surface {
            background-color: transparent;
        }

        window.main-window-surface {
            background-color: #17212b;
            color: #f5f5f5;
        }

        .master-bubble {
            border-radius: 999px;
            background: linear-gradient(145deg, #cba6f7, #89b4fa);
            color: #11111b;
            box-shadow: 0 4px 12px rgba(0, 0, 0, 0.45);
            padding: 0;
        }

        .master-bubble:hover {
            background: linear-gradient(145deg, #d8b9ff, #a3c6ff);
        }

        .chat-bubble-btn {
            border-radius: 999px;
            color: #ffffff;
            font-weight: 800;
            font-size: 15px;
            box-shadow: 0 3px 8px rgba(0, 0, 0, 0.40);
            border: 2px solid rgba(255, 255, 255, 0.18);
            padding: 0;
        }

        .chat-bubble-active {
            border: 3px solid #64b5ef;
        }

        .service-whatsapp {
            background: linear-gradient(145deg, #25D366, #128C7E);
        }

        .service-whatsapp-biz {
            background: linear-gradient(145deg, #00a884, #075e54);
        }

        .service-telegram {
            background: linear-gradient(145deg, #2AABEE, #229ED9);
        }

        .service-signal {
            background: linear-gradient(145deg, #3A76F0, #2C56C8);
        }

        .avatar-color-0 {
            background: linear-gradient(145deg, #ff885e, #e56542);
        }
        .avatar-color-1 {
            background: linear-gradient(145deg, #a695e7, #7b68ee);
        }
        .avatar-color-2 {
            background: linear-gradient(145deg, #7bc862, #53a642);
        }
        .avatar-color-3 {
            background: linear-gradient(145deg, #65aadd, #3d85c6);
        }
        .avatar-color-4 {
            background: linear-gradient(145deg, #ee7aae, #d45087);
        }
        .avatar-color-5 {
            background: linear-gradient(145deg, #6ec9cb, #3ea8ab);
        }
        .avatar-color-6 {
            background: linear-gradient(145deg, #faa774, #e67e22);
        }

        .avatar-photo-frame {
            border-radius: 999px;
            background-color: #242f3d;
        }

        .badge-unread {
            background-color: #4ecc5e;
            color: #0e1621;
            border-radius: 999px;
            font-size: 11px;
            font-weight: 800;
            padding: 1px 6px;
            min-width: 18px;
            min-height: 18px;
        }

        .badge-unread-muted {
            background-color: #3e546a;
            color: #b8c7d4;
            border-radius: 999px;
            font-size: 11px;
            font-weight: 700;
            padding: 1px 6px;
            min-width: 18px;
            min-height: 18px;
        }

        .badge-service {
            background-color: #0e1621;
            color: #cdd6f4;
            border-radius: 999px;
            font-size: 9px;
            font-weight: 800;
            padding: 1px 4px;
            border: 1px solid rgba(255, 255, 255, 0.22);
        }

        .chat-panel {
            background-color: #0e1621;
            color: #f5f5f5;
            border-radius: 16px;
            border: 2px solid rgba(100, 181, 239, 0.35);
            padding: 10px;
            box-shadow: 0 8px 24px rgba(0, 0, 0, 0.55);
        }

        .chat-header-title {
            font-weight: 700;
            font-size: 14px;
            color: @md_on_surface;
        }

        .chat-header-sub {
            font-size: 12px;
            color: @md_on_surface_variant;
        }

        .preview-sender {
            font-size: 12px;
            color: @md_primary;
            font-weight: 600;
        }

        .preview-media {
            color: #64b5ef;
        }

        .msg-incoming {
            background-color: #182533;
            color: #f5f5f5;
            border-radius: 14px 14px 14px 4px;
            padding: 8px 10px;
        }

        .msg-outgoing {
            background-color: #2b5278;
            color: #f5f5f5;
            border-radius: 14px 14px 4px 14px;
            padding: 8px 10px;
        }

        .msg-reply-quote {
            background-color: rgba(100, 181, 239, 0.14);
            border-left: 3px solid #64b5ef;
            border-radius: 4px;
            padding: 3px 8px;
            font-size: 11px;
            color: #b8c7d4;
        }

        .msg-text-label {
            font-size: 13px;
            color: #f5f5f5;
        }

        .msg-text-label link {
            color: #64b5ef;
            text-decoration: underline;
        }

        .msg-image-btn {
            background-color: @md_surface_container_high;
            border-radius: 12px;
            padding: 0;
            border: 1px solid alpha(@md_outline_variant, 0.55);
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .msg-image-btn:hover {
            opacity: 0.94;
            border-color: alpha(@md_primary, 0.65);
        }

        .msg-meta {
            font-size: 10px;
            color: @md_on_surface_variant;
        }

        /* Botón discreto en cada mensaje para abrir reacciones bajo demanda y opciones (Editar/Borrar/Responder) */
        .msg-context-trigger > button {
            background-color: rgba(255, 255, 255, 0.04);
            color: #8fa3b8;
            border-radius: 999px;
            padding: 1px 7px;
            min-height: 20px;
            min-width: 24px;
            font-size: 11px;
            border: none;
        }

        .msg-context-trigger > button:hover {
            background-color: rgba(100, 181, 239, 0.22);
            color: #ffffff;
        }

        /* Popover contextual estilo Telegram Desktop */
        popover.tg-context-popover > contents {
            background-color: #17212b;
            color: #f5f5f5;
            border-radius: 12px;
            border: 1px solid rgba(100, 181, 239, 0.28);
            padding: 8px;
            box-shadow: 0 6px 20px rgba(0, 0, 0, 0.55);
        }

        .popover-emoji-btn {
            background-color: transparent;
            border-radius: 8px;
            padding: 3px 5px;
            min-width: 30px;
            min-height: 30px;
            font-size: 16px;
            border: none;
        }

        .popover-emoji-btn:hover {
            background-color: #2b5278;
        }

        .popover-menu-btn {
            background-color: transparent;
            color: #e3effa;
            border-radius: 7px;
            padding: 6px 10px;
            font-size: 12px;
            font-weight: 600;
            border: none;
        }

        .popover-menu-btn:hover {
            background-color: #242f3d;
            color: #ffffff;
        }

        .popover-menu-danger {
            color: #ff7b7b;
        }

        .popover-menu-danger:hover {
            background-color: rgba(255, 90, 90, 0.18);
            color: #ff9e9e;
        }

        /* Barra contextual de Respuesta / Edición encima de la caja de texto */
        .compose-banner {
            background-color: #17212b;
            border-left: 3px solid #64b5ef;
            border-radius: 8px;
            padding: 5px 10px;
        }

        .compose-banner-title {
            font-size: 11px;
            font-weight: 800;
            color: #64b5ef;
        }

        .compose-banner-sub {
            font-size: 11px;
            color: #b8c7d4;
        }

        /* Separador de "Mensajes no leídos" estilo Telegram Desktop/Móvil */
        .unread-divider-bar {
            background-color: #1f2f3f;
            color: #64b5ef;
            border-radius: 8px;
            padding: 4px 12px;
            margin-top: 4px;
            margin-bottom: 4px;
            font-size: 11px;
            font-weight: 700;
            border: 1px solid rgba(100, 181, 239, 0.22);
        }

        /* Pastillas de reacciones activas */
        .reaction-pill {
            background-color: #223346;
            color: #e3effa;
            border-radius: 999px;
            padding: 2px 8px;
            font-size: 11px;
            font-weight: 700;
            border: 1px solid rgba(100, 181, 239, 0.25);
            min-height: 22px;
        }

        .reaction-pill:hover {
            background-color: #2b5278;
            color: #ffffff;
        }

        .media-chip-btn {
            background-image: none;
            background-color: @md_surface_container_highest;
            color: @md_on_surface;
            border: 1px solid alpha(@md_outline_variant, 0.8);
            border-radius: 999px;
            padding: 8px 16px;
            font-weight: 700;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .media-chip-btn:hover {
            background-color: @md_primary_container;
            color: @md_on_primary_container;
        }

        /* Reintento tras un error terminal de descarga: misma altura que
           «Descargar», pero con acento de advertencia y texto explícito. */
        .media-retry-btn {
            background-image: none;
            background-color: alpha(@md_error, 0.16);
            color: @md_error;
            border: 1px solid alpha(@md_error, 0.55);
            border-radius: 999px;
            padding: 8px 16px;
            font-size: 12px;
            font-weight: 700;
        }

        .media-retry-btn:hover {
            background-color: alpha(@md_error, 0.28);
        }

        .media-card {
            background-color: @md_surface_container;
            border: 1px solid alpha(@md_outline_variant, 0.7);
            border-radius: 16px;
            padding: 12px 14px;
        }

        .media-title {
            font-weight: 700;
            font-size: 12px;
            color: @md_on_surface;
        }

        .media-time {
            font-size: 11px;
            color: @md_on_surface_variant;
        }

        .media-player {
            background-color: @md_surface_container_high;
            border-radius: 16px;
            padding: 8px 10px;
        }

        .media-play-btn {
            background-image: none;
            background-color: @md_primary;
            color: @md_on_primary;
            border-radius: 999px;
            min-width: 40px;
            min-height: 40px;
            padding: 0;
            border: none;
            font-weight: 800;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .media-play-btn:hover {
            background-color: @md_on_primary_container;
        }

        .media-video {
            border-radius: 12px;
            background-color: #000000;
            border: 1px solid alpha(@md_outline_variant, 0.5);
        }

        .media-ephemeral-btn {
            background-image: none;
            background-color: @md_tertiary_container;
            color: @md_on_tertiary;
            border: 1px solid alpha(@md_tertiary, 0.55);
            border-radius: 999px;
            padding: 10px 16px;
            font-weight: 700;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .media-ephemeral-btn:hover {
            color: @md_on_surface;
            background-color: alpha(@md_tertiary, 0.32);
        }

        .media-expired {
            background-color: alpha(@md_error_container, 0.55);
            color: @md_error;
            border-radius: 12px;
            padding: 8px 12px;
            font-size: 12px;
            font-weight: 600;
        }

        .media-viewer-surface {
            background-color: @md_surface;
            color: @md_on_surface;
            padding: 16px;
        }

        .media-viewer-status {
            background-color: alpha(@md_primary_container, 0.55);
            color: @md_on_primary_container;
            border-radius: 999px;
            padding: 4px 14px;
            font-size: 12px;
            font-weight: 700;
        }

        .date-separator {
            font-size: 10px;
            color: #8fa3b8;
            background-color: rgba(100, 181, 239, 0.10);
            border-radius: 999px;
            padding: 3px 12px;
            margin: 4px 0;
        }

        .msg-status {
            font-size: 11px;
            font-weight: 700;
            padding-left: 4px;
        }

        .msg-status-sending {
            color: #8fa3b8;
        }

        .msg-status-sent {
            color: #b8c7d4;
        }

        .msg-status-read {
            color: #64b5ef;
        }

        .pinned-message-bar {
            background-color: @md_surface_container;
            border-left: 3px solid @md_primary;
            border-radius: 12px;
            padding: 8px 12px;
        }

        .pinned-message-title {
            font-size: 11px;
            font-weight: 700;
            color: @md_primary;
        }

        .pinned-message-preview {
            font-size: 12px;
            color: @md_on_surface_variant;
        }

        .chat-pin-indicator {
            font-size: 10px;
            color: #8fa3b8;
        }

        .reaction-pill-row {
            padding-bottom: 4px;
        }

        .empty-state {
            padding: 32px 16px;
        }

        .empty-state-icon {
            font-size: 32px;
            opacity: 0.75;
        }

        .empty-state-title {
            font-size: 14px;
            font-weight: 700;
            color: #e3effa;
        }

        .empty-state-sub {
            font-size: 12px;
            color: #9fb2c4;
        }

        .msg-entry {
            background-color: @md_surface_container_high;
            color: @md_on_surface;
            border-radius: 999px;
            padding: 8px 16px;
            border: 1px solid transparent;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .msg-entry:focus {
            border-color: @md_primary;
            background-color: @md_surface_container_highest;
        }

        .send-btn {
            background-image: none;
            background-color: @md_primary;
            color: @md_on_primary;
            font-weight: 700;
            border-radius: 999px;
            padding: 8px 18px;
            border: none;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .send-btn:hover {
            background-color: @md_on_primary_container;
        }

        .icon-btn,
        .icon-menu-btn > button {
            background-image: none;
            background-color: @md_surface_container_high;
            color: @md_on_surface_variant;
            border-radius: 999px;
            padding: 0;
            min-width: 40px;
            min-height: 40px;
            font-size: 13px;
            font-weight: 700;
            border: none;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .icon-btn:hover,
        .icon-menu-btn > button:hover {
            background-color: @md_surface_container_highest;
            color: @md_on_surface;
        }

        .scroll-bottom-btn {
            background-color: #242f3d;
            color: #b8c7d4;
            border-radius: 999px;
            min-width: 38px;
            min-height: 38px;
            font-size: 16px;
            font-weight: 800;
            border: 1px solid rgba(255, 255, 255, 0.10);
            box-shadow: 0 3px 10px rgba(0, 0, 0, 0.45);
            margin-right: 14px;
            margin-bottom: 12px;
        }

        .scroll-bottom-btn:hover {
            background-color: #2b5278;
            color: #ffffff;
        }

        .category-tab-bar {
            background-color: @md_surface_container;
            border-radius: 999px;
            padding: 4px;
        }

        .category-tab-btn {
            background-image: none;
            background-color: transparent;
            color: @md_on_surface_variant;
            border-radius: 999px;
            padding: 6px 10px;
            font-size: 11px;
            font-weight: 700;
            border: none;
        }

        .category-tab-btn:hover {
            background-color: @md_surface_container_high;
            color: @md_on_surface;
        }

        .category-tab-active {
            background-color: @md_primary_container;
            color: @md_on_primary_container;
            font-weight: 800;
        }

        .main-chat-paned > separator {
            background-color: #101921;
            min-width: 5px;
        }

        .main-chat-paned > separator:hover,
        .main-chat-paned > separator:active {
            background-color: #5288c1;
        }

        .service-sidebar {
            background-color: #0e1621;
            border-right: 1px solid #101921;
            padding: 10px 8px;
        }

        .service-filter-btn {
            border-radius: 12px;
            background-color: transparent;
            color: #e3effa;
            font-weight: 800;
            font-size: 12px;
            min-width: 44px;
            min-height: 44px;
            padding: 0;
            border: 1px solid transparent;
            opacity: 0.9;
        }

        .service-filter-btn:hover {
            background-color: rgba(255, 255, 255, 0.06);
            opacity: 1;
        }

        .service-filter-active {
            border: 2px solid #64b5ef;
            background-color: rgba(255, 255, 255, 0.08);
            color: #ffffff;
            opacity: 1;
        }

        .account-row {
    border-radius: 12px;
    background-color: rgba(255, 255, 255, 0.04);
    border: 1px solid rgba(255, 255, 255, 0.06);
    padding: 10px;
}

.account-row > label:first-child {
    font-size: 13px;
}

.account-row .chat-header-sub {
    font-size: 11px;
}

.account-row .status-pill-ok,
.account-row .status-pill-warn,
.account-row .status-pill-error {
    font-size: 11px;
}

.contacts-column {
            background-color: @md_surface;
            padding: 8px;
        }

        .contact-card {
            background-image: none;
            background-color: transparent;
            border-radius: 12px;
            padding: 8px 10px;
            border: none;
            transition: background-color 180ms ease-out, color 180ms ease-out, border-color 180ms ease-out;
        }

        .contact-card:hover {
            background-color: @md_surface_container;
        }

        .contact-card-active {
            background-color: @md_surface_container_high;
            box-shadow: inset 3px 0 0 0 @md_primary;
        }

        .contact-avatar {
            border-radius: 999px;
            color: #ffffff;
            font-weight: 800;
            font-size: 14px;
        }

        .window-chat-column {
            background-color: @md_surface;
            padding: 10px;
        }

        .window-chat-header-bar {
            background-color: @md_surface_container;
            border-radius: 16px;
            padding: 8px 14px;
            min-height: 52px;
        }

        .sync-card {
            background-color: #17212b;
            border-radius: 12px;
            border: 1px solid rgba(100, 181, 239, 0.22);
            padding: 16px;
        }

        .qr-frame {
            background-color: #ffffff;
            border-radius: 16px;
            padding: 12px;
            min-width: 264px;
            min-height: 300px;
        }

        .qr-image {
            background-color: #ffffff;
        }

        .qr-frame > label {
            color: #080a1c;
            font-weight: 600;
        }

        .status-pill-ok {
            background-color: rgba(78, 204, 94, 0.18);
            color: #4ecc5e;
            border-radius: 999px;
            padding: 4px 12px;
            font-weight: 700;
            font-size: 12px;
        }

        .status-pill-error {
            background-color: rgba(255, 107, 107, 0.18);
            color: #ff8a8a;
            border-radius: 999px;
            padding: 4px 12px;
            font-weight: 700;
            font-size: 12px;
        }

        .status-pill-warn {
            background-color: rgba(249, 226, 175, 0.15);
            color: #f9e2af;
            border-radius: 999px;
            padding: 4px 12px;
            font-weight: 700;
            font-size: 12px;
        }

        /* Transiciones suaves comunes (Material 3) */
        button,
        .contact-card,
        .category-tab-btn,
        .service-filter-btn {
            transition: background-color 120ms ease, color 120ms ease,
                        border-color 120ms ease, opacity 120ms ease;
        }

        .msg-incoming,
        .msg-outgoing {
            transition: background-color 120ms ease;
        }

        .chat-panel {
            transition: box-shadow 150ms ease;
        }
        "#,
    );

    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::read_image_dimensions;

    #[test]
    fn icono_del_kit_es_un_png_valido() {
        assert!(
            SILFO_ICON_PNG.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "el icono embebido debe ser un PNG"
        );
        assert!(
            read_image_dimensions(Path::new("silfo-kit-v1/png/silfo-icon-256.png"))
                .is_some_and(|(w, h)| w > 0 && h > 0),
            "debe poder leerse la resolución del icono del kit"
        );
    }
}
