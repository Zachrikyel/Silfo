//! Composer compartido entre Modo Ventana y Modo Burbuja.
//!
//! Un solo lugar define el orden Material 3 de la barra de entrada
//! (`adjunto → texto → emojis → enviar`) y el menú de adjuntos. Las opciones que
//! todavía no tienen flujo real en el motor no se dibujan: nada visible es inerte.

use gtk4::gio;
use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Entry, EventControllerMotion, FileDialog, Orientation, Popover};
use std::cell::RefCell;
use std::rc::Rc;
use tokio::sync::mpsc as tokio_mpsc;

use crate::backends::signal::SignalCommand;
use crate::backends::telegram::TelegramCommand;
use crate::model::ChatId;
use crate::ui::messages::show_attachment_preview;
use crate::ui::style::TELEGRAM_REACTION_EMOJIS;

pub(crate) struct Composer {
    pub(crate) row: GtkBox,
    pub(crate) entry: Entry,
}

/// Tipo de adjunto que ofrece el menú del clip. Cada variante tiene un flujo
/// real: abre el selector con su filtro y reutiliza el diálogo de vista previa.
#[derive(Clone, Copy)]
enum AttachmentFilter {
    PhotoOrVideo,
    Document,
    Music,
}

impl AttachmentFilter {
    fn label(self) -> &'static str {
        match self {
            AttachmentFilter::PhotoOrVideo => "🖼️ Foto o vídeo",
            AttachmentFilter::Document => "📄 Documento",
            AttachmentFilter::Music => "🎵 Música",
        }
    }

    fn accepts(self, path: &std::path::Path) -> bool {
        let kind = crate::util::media_kind_from_path(path);
        match self {
            AttachmentFilter::PhotoOrVideo => matches!(
                kind,
                crate::model::MediaKind::Photo | crate::model::MediaKind::Video
            ),
            AttachmentFilter::Music => matches!(
                kind,
                crate::model::MediaKind::Audio | crate::model::MediaKind::Voice
            ),
            AttachmentFilter::Document => true,
        }
    }

    fn as_file(self) -> bool {
        matches!(self, AttachmentFilter::Document)
    }

    fn install_filters(self, dialog: &FileDialog) {
        let filter = gtk4::FileFilter::new();
        match self {
            AttachmentFilter::PhotoOrVideo => {
                filter.set_name(Some("Fotos y vídeos"));
                filter.add_mime_type("image/*");
                filter.add_mime_type("video/*");
            }
            AttachmentFilter::Music => {
                filter.set_name(Some("Audio"));
                filter.add_mime_type("audio/*");
            }
            AttachmentFilter::Document => {
                filter.set_name(Some("Todos los archivos"));
                filter.add_mime_type("*/*");
            }
        }
        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));
    }
}

/// Construye la barra de entrada. `active_chat` es el mismo `RefCell` que usa
/// cada modo, de modo que los adjuntos siempre van al chat visible.
pub(crate) fn build_composer(
    active_chat: Rc<RefCell<Option<ChatId>>>,
    tg_cmd_tx: tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: tokio_mpsc::UnboundedSender<SignalCommand>,
) -> Composer {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.add_css_class("composer-row");

    let attach_btn = Button::with_label("📎");
    attach_btn.add_css_class("icon-btn");
    attach_btn.set_tooltip_text(Some("Adjuntar: foto, vídeo, documento o música"));

    let entry = Entry::new();
    entry.set_placeholder_text(Some("Escribe un mensaje..."));
    entry.add_css_class("msg-entry");
    entry.set_hexpand(true);
    // El envío es con Enter; se documenta en la ayuda accesible y el tooltip
    // porque no hay botón visible que lo anuncie.
    entry.set_tooltip_text(Some("Enter para enviar"));
    entry.update_property(&[gtk4::accessible::Property::Description(
        "Enter para enviar el mensaje",
    )]);

    row.append(&attach_btn);
    row.append(&entry);
    row.append(&build_emoji_menu(&entry));
    // El micrófono y los catálogos de stickers/GIF solo aparecerán cuando exista
    // envío real (caps.voice_notes / caps.stickers / caps.gifs). Hoy no se dibujan.
    // Tampoco se dibuja «Enviar»: Enter ya ejecuta la misma operación y el botón
    // duplicaba la acción.

    let attach_popover =
        build_attachment_popover(&attach_btn, &entry, active_chat, tg_cmd_tx, sg_cmd_tx);
    attach_popover.set_parent(&attach_btn);

    Composer { row, entry }
}

/// Conecta un botón con su `Popover` compartiendo una única semántica:
///
/// - El hover abre el menú, pero no cuenta como intención de pulsar.
/// - El primer clic tras un hover lo mantiene abierto (no lo cierra).
/// - Un clic posterior lo alterna.
/// - Escape y clic fuera lo cierran (los gestiona GTK).
///
/// Antes cada menú implementaba su propia lógica y el clic inmediatamente
/// posterior al hover cerraba el menú recién aparecido.
fn wire_popover_trigger(button: &Button, popover: &Popover) {
    let opened_by_hover = Rc::new(std::cell::Cell::new(false));

    let motion = EventControllerMotion::new();
    let popover_hover = popover.clone();
    let hover_flag = Rc::clone(&opened_by_hover);
    motion.connect_enter(move |_, _, _| {
        if !popover_hover.is_visible() {
            popover_hover.popup();
            hover_flag.set(true);
        }
    });
    button.add_controller(motion);

    // Cualquier cierre real (Escape, clic fuera, elegir una opción) limpia la
    // marca de «abierto por hover» para que el siguiente clic abra.
    let closed_flag = Rc::clone(&opened_by_hover);
    popover.connect_closed(move |_| closed_flag.set(false));

    let popover_click = popover.clone();
    let click_flag = Rc::clone(&opened_by_hover);
    button.connect_clicked(move |_| {
        if popover_click.is_visible() {
            if click_flag.replace(false) {
                // Vino de un hover: el clic confirma y mantiene abierto.
                return;
            }
            popover_click.popdown();
        } else {
            popover_click.popup();
        }
    });
}

/// Menú de adjuntos que se despliega al posar el cursor sobre el clip. Las
/// opciones sin backend (artículo, ubicación) no se muestran.
fn build_attachment_popover(
    attach_btn: &Button,
    entry: &Entry,
    active_chat: Rc<RefCell<Option<ChatId>>>,
    tg_cmd_tx: tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: tokio_mpsc::UnboundedSender<SignalCommand>,
) -> Popover {
    let popover = Popover::new();
    popover.add_css_class("tg-context-popover");
    popover.set_has_arrow(true);

    let vbox = GtkBox::new(Orientation::Vertical, 2);
    vbox.set_margin_top(4);
    vbox.set_margin_bottom(4);

    for filter in [
        AttachmentFilter::PhotoOrVideo,
        AttachmentFilter::Document,
        AttachmentFilter::Music,
    ] {
        let button = Button::with_label(filter.label());
        button.add_css_class("popover-menu-btn");
        button.set_halign(gtk4::Align::Fill);

        let parent_btn = attach_btn.clone();
        let entry_ref = entry.clone();
        let active_ref = Rc::clone(&active_chat);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let popover_ref = popover.downgrade();
        button.connect_clicked(move |_| {
            if let Some(popover) = popover_ref.upgrade() {
                popover.popdown();
            }
            open_attachment_dialog(&parent_btn, &entry_ref, &active_ref, &tg_tx, &sg_tx, filter);
        });
        vbox.append(&button);
    }

    popover.set_child(Some(&vbox));
    wire_popover_trigger(attach_btn, &popover);

    popover
}

fn open_attachment_dialog(
    parent_btn: &Button,
    entry: &Entry,
    active_chat: &Rc<RefCell<Option<ChatId>>>,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
    filter: AttachmentFilter,
) {
    let Some(chat_id) = active_chat.borrow().clone() else {
        return;
    };
    let parent = parent_btn
        .root()
        .and_then(|root| root.downcast::<gtk4::Window>().ok());

    let dialog = FileDialog::builder()
        .title(format!("Adjuntar · {}", filter.label()))
        .build();
    filter.install_filters(&dialog);

    let parent_for_preview = parent.clone();
    let entry_ref = entry.clone();
    let tg_tx = tg_cmd_tx.clone();
    let sg_tx = sg_cmd_tx.clone();
    dialog.open(parent.as_ref(), None::<&gio::Cancellable>, move |result| {
        let Ok(file) = result else {
            return;
        };
        let Some(path) = file.path() else {
            return;
        };
        if !filter.accepts(&path) {
            return;
        }
        let caption = entry_ref.text().trim().to_string();
        let cid = chat_id.clone();
        let tg_send = tg_tx.clone();
        let sg_send = sg_tx.clone();
        let entry_send = entry_ref.clone();
        let on_send: Rc<dyn Fn(std::path::PathBuf, String, bool)> =
            Rc::new(move |path, caption, as_file| {
                entry_send.set_text("");
                send_attachment(&cid, path, caption, as_file, &tg_send, &sg_send);
            });
        show_attachment_preview(
            parent_for_preview.as_ref(),
            path,
            caption,
            filter.as_file(),
            on_send,
        );
    });
}

fn send_attachment(
    chat_id: &ChatId,
    path: std::path::PathBuf,
    caption: String,
    as_file: bool,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
) {
    if chat_id.starts_with("tg_") {
        let _ = tg_cmd_tx.send(TelegramCommand::SendAttachment {
            chat_id: chat_id.clone(),
            path,
            caption,
            reply_to_msg_id: None,
            as_file,
        });
    } else if chat_id.starts_with("sg_") {
        let _ = sg_cmd_tx.send(SignalCommand::SendAttachment {
            chat_id: chat_id.clone(),
            path,
            caption,
        });
    }
    crate::ui::trigger_refresh();
}

/// Menú de emojis que inserta el elegido en la posición del cursor. Es la
/// implementación única para Ventana y Burbuja; se abre al posar el cursor o al
/// pulsar, como el cliente oficial.
fn build_emoji_menu(entry: &Entry) -> Button {
    let button = Button::with_label("😊");
    button.add_css_class("icon-btn");
    button.set_tooltip_text(Some("Emojis, stickers y GIF"));

    let popover = Popover::new();
    popover.add_css_class("tg-context-popover");
    popover.set_has_arrow(true);
    let grid = GtkBox::new(Orientation::Vertical, 4);

    for row in TELEGRAM_REACTION_EMOJIS.chunks(4) {
        let row_box = GtkBox::new(Orientation::Horizontal, 2);
        for emoji in row {
            let emoji_button = Button::with_label(emoji);
            emoji_button.add_css_class("popover-emoji-btn");
            let entry_ref = entry.clone();
            let popover_ref = popover.downgrade();
            let emoji = (*emoji).to_string();
            emoji_button.connect_clicked(move |_| {
                let mut position = entry_ref.position();
                entry_ref.insert_text(&emoji, &mut position);
                entry_ref.set_position(position);
                if let Some(popover) = popover_ref.upgrade() {
                    popover.popdown();
                }
            });
            row_box.append(&emoji_button);
        }
        grid.append(&row_box);
    }

    popover.set_child(Some(&grid));
    popover.set_parent(&button);
    wire_popover_trigger(&button, &popover);

    button
}
