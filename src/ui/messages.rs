//! Renderizado de mensajes, adjuntos y menús contextuales.

use gtk4::gdk;
use gtk4::glib;
use gtk4::pango::EllipsizeMode;
use gtk4::prelude::*;
use gtk4::{
    AlertDialog, Align, Box as GtkBox, Button, CheckButton, Entry, FileDialog, GestureClick, Label,
    MediaFile, MediaStream, Orientation, Overflow, Picture, PolicyType, Popover, Scale,
    ScrolledWindow, Video, Widget, Window,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;

use crate::backends;
use crate::backends::signal::SignalCommand;
use crate::backends::telegram::TelegramCommand;
use crate::backends::{BackendCapabilities, BackendKind};
use crate::media_pipeline::{display_name, format_duration_ms, human_size};
use crate::model::{
    ChatId, ChatSession, ComposeAction, MediaDownloadState, MediaKind, MessageExpiration,
    MessageId, MockMessage,
};
use crate::ui::style::TELEGRAM_REACTION_EMOJIS;
use crate::ui::trigger_refresh;
use crate::util::{
    compute_proportional_size, format_compact_count, is_renderable_image_file, single_line_preview,
};

pub(crate) fn copy_text_to_clipboard(text: &str) {
    if let Some(display) = gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

pub(crate) fn update_compose_banner_ui(
    chat_id: &str,
    compose_action: &Rc<RefCell<Option<ComposeAction>>>,
    banner_box: &GtkBox,
    title_lbl: &Label,
    sub_lbl: &Label,
) {
    match compose_action.borrow().as_ref() {
        Some(ComposeAction::Reply {
            chat_id: cid,
            sender,
            preview,
            ..
        }) if cid == chat_id => {
            title_lbl.set_text(&format!("↩ Respondiendo a {}", sender));
            sub_lbl.set_text(preview);
            banner_box.set_visible(true);
        }
        Some(ComposeAction::Edit {
            chat_id: cid,
            original_text,
            ..
        }) if cid == chat_id => {
            title_lbl.set_text("✏️ Editando mensaje");
            sub_lbl.set_text(&single_line_preview(original_text));
            banner_box.set_visible(true);
        }
        _ => {
            banner_box.set_visible(false);
        }
    }
}

thread_local! {
    /// Solo un audio suena a la vez en toda la aplicación.
    static ACTIVE_AUDIO: RefCell<Vec<MediaStream>> = const { RefCell::new(Vec::new()) };
}

/// Reproductor integrado de notas de voz y audios (`gtk4::MediaFile`), sin procesos externos.
///
/// El `MediaFile` se crea la primera vez que se pulsa reproducir. Construir uno
/// por cada nota de voz del historial abría decenas de pipelines GStreamer y
/// podía agotar los descriptores de archivo.
pub(crate) fn build_audio_player(path: &Path, kind: MediaKind) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.add_css_class("media-player");
    row.set_halign(Align::Start);

    let play_btn = Button::with_label("▶");
    play_btn.add_css_class("media-play-btn");
    play_btn.set_valign(Align::Center);

    let info_box = GtkBox::new(Orientation::Vertical, 2);
    info_box.set_hexpand(true);
    let title = Label::new(Some(match kind {
        MediaKind::Voice => "🎙️ Nota de voz",
        _ => "🎵 Audio",
    }));
    title.add_css_class("media-title");
    title.set_halign(Align::Start);

    let slider = Scale::with_range(Orientation::Horizontal, 0.0, 1000.0, 1.0);
    slider.set_draw_value(false);
    slider.set_hexpand(true);
    slider.set_sensitive(false);

    let time_lbl = Label::new(Some("00:00"));
    time_lbl.add_css_class("media-time");
    time_lbl.set_halign(Align::End);

    info_box.append(&title);
    info_box.append(&slider);
    row.append(&play_btn);
    row.append(&info_box);
    row.append(&time_lbl);

    let stream_cell: Rc<RefCell<Option<MediaFile>>> = Rc::new(RefCell::new(None));

    {
        let stream_cell = Rc::clone(&stream_cell);
        let btn = play_btn.clone();
        let slider_ref = slider.clone();
        let time_ref = time_lbl.clone();
        let path_owned = path.to_path_buf();
        play_btn.connect_clicked(move |_| {
            if stream_cell.borrow().is_none() {
                let stream = MediaFile::for_filename(&path_owned);
                {
                    let slider_ref = slider_ref.clone();
                    let time_ref = time_ref.clone();
                    let stream_prepare = stream.clone();
                    stream.connect_notify_local(Some("duration"), move |_, _| {
                        let duration = stream_prepare.duration();
                        if duration > 0 {
                            slider_ref.set_sensitive(true);
                            time_ref.set_text(&format_duration_ms(duration));
                        }
                    });
                }
                {
                    let slider_ref = slider_ref.clone();
                    let time_ref = time_ref.clone();
                    let stream_time = stream.clone();
                    stream.connect_notify_local(Some("timestamp"), move |_, _| {
                        let duration = stream_time.duration();
                        let timestamp = stream_time.timestamp();
                        if duration > 0 {
                            slider_ref.set_value(
                                (timestamp as f64 / duration as f64 * 1000.0).clamp(0.0, 1000.0),
                            );
                        }
                        time_ref.set_text(&format_duration_ms(timestamp));
                    });
                }
                {
                    let btn_ref = btn.clone();
                    stream.connect_notify_local(Some("playing"), move |stream, _| {
                        btn_ref.set_label(if stream.is_playing() { "⏸" } else { "▶" });
                    });
                }
                *stream_cell.borrow_mut() = Some(stream);
            }

            let stream = stream_cell.borrow().clone().expect("stream recién creado");
            if stream.is_playing() {
                stream.pause();
                btn.set_label("▶");
            } else {
                ACTIVE_AUDIO.with(|active| {
                    for other in active.borrow().iter() {
                        other.pause();
                    }
                });
                ACTIVE_AUDIO.with(|active| {
                    let mut list = active.borrow_mut();
                    let stream_obj: MediaStream = stream.clone().upcast();
                    list.retain(|item| item != &stream_obj);
                    list.push(stream_obj);
                });
                stream.play();
                btn.set_label("⏸");
            }
        });
    }

    {
        let stream_cell = Rc::clone(&stream_cell);
        slider.connect_change_value(move |_, _, value| {
            if let Some(stream) = stream_cell.borrow().as_ref() {
                let duration = stream.duration();
                if duration > 0 {
                    stream.seek((value / 1000.0 * duration as f64) as i64);
                }
            }
            glib::Propagation::Stop
        });
    }

    // Al cambiar de chat o reconstruir la UI, el audio debe detenerse y liberar
    // el pipeline.
    {
        let stream_cell = Rc::clone(&stream_cell);
        row.connect_destroy(move |_| {
            if let Some(stream) = stream_cell.borrow().as_ref() {
                stream.pause();
                let stream_obj: MediaStream = stream.clone().upcast();
                ACTIVE_AUDIO.with(|active| {
                    active.borrow_mut().retain(|item| item != &stream_obj);
                });
            }
            stream_cell.borrow_mut().take();
        });
    }

    row
}

/// Reproductor de vídeo integrado (GTK MediaFile), con controles propios.
///
/// El `MediaFile` se crea **al pulsar reproducir**, no al construir la burbuja.
/// Un chat con decenas de vídeos ya no abre decenas de pipelines GStreamer (y
/// sus descriptores) solo por pintarse, que era la ruta del aborto EMFILE.
pub(crate) fn build_video_player(path: &Path, max_w: i32, max_h: i32) -> GtkBox {
    let column = GtkBox::new(Orientation::Vertical, 6);
    column.add_css_class("media-player");
    column.set_halign(Align::Start);

    let video = Video::new();
    video.set_size_request(max_w, max_h);
    video.add_css_class("media-video");

    let controls = GtkBox::new(Orientation::Horizontal, 8);
    let play_btn = Button::with_label("▶");
    play_btn.add_css_class("media-play-btn");
    let slider = Scale::with_range(Orientation::Horizontal, 0.0, 1000.0, 1.0);
    slider.set_draw_value(false);
    slider.set_hexpand(true);
    slider.set_sensitive(false);
    let time_lbl = Label::new(Some("00:00"));
    time_lbl.add_css_class("media-time");

    controls.append(&play_btn);
    controls.append(&slider);
    controls.append(&time_lbl);
    column.append(&video);
    column.append(&controls);

    let stream_cell: Rc<RefCell<Option<MediaFile>>> = Rc::new(RefCell::new(None));

    {
        let stream_cell = Rc::clone(&stream_cell);
        let video_ref = video.clone();
        let slider_ref = slider.clone();
        let time_ref = time_lbl.clone();
        let btn = play_btn.clone();
        let path_owned = path.to_path_buf();
        play_btn.connect_clicked(move |_| {
            if stream_cell.borrow().is_none() {
                let stream = MediaFile::for_filename(&path_owned);
                video_ref.set_media_stream(Some(&stream));

                {
                    let slider_ref = slider_ref.clone();
                    let time_ref = time_ref.clone();
                    let stream_prepare = stream.clone();
                    stream.connect_notify_local(Some("duration"), move |_, _| {
                        let duration = stream_prepare.duration();
                        if duration > 0 {
                            slider_ref.set_sensitive(true);
                            time_ref.set_text(&format_duration_ms(duration));
                        }
                    });
                }
                {
                    let slider_ref = slider_ref.clone();
                    let time_ref = time_ref.clone();
                    let stream_time = stream.clone();
                    stream.connect_notify_local(Some("timestamp"), move |_, _| {
                        let duration = stream_time.duration();
                        let timestamp = stream_time.timestamp();
                        if duration > 0 {
                            slider_ref.set_value(
                                (timestamp as f64 / duration as f64 * 1000.0).clamp(0.0, 1000.0),
                            );
                        }
                        time_ref.set_text(&format_duration_ms(timestamp));
                    });
                }
                {
                    let btn_ref = btn.clone();
                    stream.connect_notify_local(Some("playing"), move |stream, _| {
                        btn_ref.set_label(if stream.is_playing() { "⏸" } else { "▶" });
                    });
                }

                *stream_cell.borrow_mut() = Some(stream);
            }

            let stream = stream_cell.borrow().clone().expect("stream recién creado");
            if stream.is_playing() {
                stream.pause();
                btn.set_label("▶");
            } else {
                ACTIVE_AUDIO.with(|active| {
                    for other in active.borrow().iter() {
                        other.pause();
                    }
                });
                stream.play();
                btn.set_label("⏸");
            }
        });
    }
    {
        let stream_cell = Rc::clone(&stream_cell);
        slider.connect_change_value(move |_, _, value| {
            if let Some(stream) = stream_cell.borrow().as_ref() {
                let duration = stream.duration();
                if duration > 0 {
                    stream.seek((value / 1000.0 * duration as f64) as i64);
                }
            }
            glib::Propagation::Stop
        });
    }

    {
        let stream_cell = Rc::clone(&stream_cell);
        let video_ref = video.clone();
        column.connect_destroy(move |_| {
            if let Some(stream) = stream_cell.borrow().as_ref() {
                stream.pause();
            }
            // Liberar el pipeline de GStreamer de inmediato; si no, cada refresco
            // dejaba reproductores vivos hasta agotar los descriptores.
            video_ref.set_media_stream(None::<&MediaStream>);
        });
    }

    column
}

/// Visor de multimedia efímera. Renderiza según el tipo real (foto, vídeo o
/// audio) y distingue «ver una sola vez» (sin cuenta atrás) de «temporizado».
pub(crate) fn open_ephemeral_viewer(
    path: &Path,
    expiration: MessageExpiration,
    media_kind: MediaKind,
    on_close: Rc<dyn Fn()>,
) {
    let viewer = Window::new();
    let title = match expiration {
        MessageExpiration::ViewOnce => "🔥 Ver una sola vez · Silfo",
        MessageExpiration::Timed(_) => "⏳ Multimedia temporizada · Silfo",
        MessageExpiration::Normal => "Multimedia · Silfo",
    };
    viewer.set_title(Some(title));
    viewer.set_default_size(820, 640);
    viewer.set_modal(true);

    let content = GtkBox::new(Orientation::Vertical, 10);
    content.add_css_class("media-viewer-surface");
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let status_text = match expiration {
        MessageExpiration::ViewOnce => "Se borrará al cerrar".to_string(),
        MessageExpiration::Timed(seconds) => format!("Se borrará en {seconds}s"),
        MessageExpiration::Normal => String::new(),
    };
    let countdown = Label::new(Some(&status_text));
    countdown.add_css_class("media-viewer-status");
    countdown.set_halign(Align::Start);

    let media_widget: Widget = match media_kind {
        MediaKind::Video => build_video_player(path, 760, 520).upcast(),
        MediaKind::Audio | MediaKind::Voice => build_audio_player(path, media_kind).upcast(),
        MediaKind::Photo | MediaKind::Sticker | MediaKind::None => {
            let picture = Picture::for_filename(path);
            picture.set_can_shrink(true);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            let scroll = ScrolledWindow::new();
            scroll.set_vexpand(true);
            scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
            scroll.set_child(Some(&picture));
            scroll.upcast()
        }
    };

    let close_btn = Button::with_label("Cerrar y borrar");
    close_btn.add_css_class("icon-btn");
    close_btn.set_halign(Align::End);

    content.append(&countdown);
    content.append(&media_widget);
    content.append(&close_btn);
    viewer.set_child(Some(&content));

    let path_owned = path.to_path_buf();
    let fired = Rc::new(std::cell::Cell::new(false));
    let finish = {
        let viewer = viewer.clone();
        let fired = Rc::clone(&fired);
        let path_owned = path_owned.clone();
        let on_close = Rc::clone(&on_close);
        move || {
            if fired.replace(true) {
                return;
            }
            let _ = std::fs::remove_file(&path_owned);
            on_close();
            viewer.close();
        }
    };

    {
        let finish = finish.clone();
        close_btn.connect_clicked(move |_| finish());
    }
    {
        let finish = finish.clone();
        viewer.connect_close_request(move |_| {
            finish();
            glib::Propagation::Proceed
        });
    }

    if let MessageExpiration::Timed(seconds) = expiration {
        let remaining = Rc::new(std::cell::Cell::new(seconds.max(1)));
        glib::timeout_add_local(Duration::from_secs(1), {
            let countdown = countdown.clone();
            let finish = finish.clone();
            let remaining = Rc::clone(&remaining);
            move || {
                let left = remaining.get() - 1;
                remaining.set(left);
                if left <= 0 {
                    finish();
                    glib::ControlFlow::Break
                } else {
                    countdown.set_text(&format!("Se borrará en {left}s"));
                    glib::ControlFlow::Continue
                }
            }
        });
    }

    viewer.present();
}

/// Modal de confirmación antes de enviar un adjunto (Modo Ventana y Modo Burbuja).
pub(crate) fn show_attachment_preview(
    parent: Option<&Window>,
    path: PathBuf,
    caption: String,
    default_as_file: bool,
    on_send: Rc<dyn Fn(PathBuf, String, bool)>,
) {
    let window = Window::new();
    window.set_title(Some("Enviar multimedia · Silfo"));
    window.set_default_size(560, 520);
    window.set_modal(true);
    if let Some(parent) = parent {
        window.set_transient_for(Some(parent));
    }

    let content = GtkBox::new(Orientation::Vertical, 10);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(14);
    content.set_margin_end(14);

    let kind = crate::util::media_kind_from_path(&path);
    let heading = Label::new(Some(match kind {
        MediaKind::Photo => "🖼️ Enviar imagen",
        MediaKind::Video => "🎞️ Enviar vídeo",
        MediaKind::Audio | MediaKind::Voice => "🎵 Enviar audio",
        _ => "📎 Enviar archivo",
    }));
    heading.add_css_class("chat-header-title");
    heading.set_halign(Align::Start);
    content.append(&heading);

    if matches!(kind, MediaKind::Photo) {
        let picture = Picture::for_filename(&path);
        picture.set_can_shrink(true);
        picture.set_size_request(480, 280);
        let scroll = ScrolledWindow::new();
        scroll.set_size_request(-1, 290);
        scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
        scroll.set_child(Some(&picture));
        content.append(&scroll);
    } else {
        let card = GtkBox::new(Orientation::Vertical, 4);
        card.add_css_class("sync-card");
        let name = Label::new(Some(&display_name(&path)));
        name.add_css_class("media-title");
        name.set_halign(Align::Start);
        let size = std::fs::metadata(&path)
            .map(|meta| human_size(meta.len()))
            .unwrap_or_else(|_| "tamaño desconocido".to_string());
        let size_lbl = Label::new(Some(&size));
        size_lbl.add_css_class("chat-header-sub");
        size_lbl.set_halign(Align::Start);
        card.append(&name);
        card.append(&size_lbl);
        content.append(&card);
    }

    let as_file = CheckButton::with_label("Enviar como archivo (sin compresión)");
    as_file.set_active(default_as_file);
    content.append(&as_file);

    let caption_entry = Entry::new();
    caption_entry.set_placeholder_text(Some("Comentario (opcional)"));
    caption_entry.add_css_class("msg-entry");
    caption_entry.set_text(&caption);

    let emoji_row = GtkBox::new(Orientation::Horizontal, 2);
    for emoji in TELEGRAM_REACTION_EMOJIS.iter().take(8) {
        let button = Button::with_label(emoji);
        button.add_css_class("popover-emoji-btn");
        let entry_ref = caption_entry.clone();
        let emoji = (*emoji).to_string();
        button.connect_clicked(move |_| {
            let mut position = entry_ref.position();
            entry_ref.insert_text(&emoji, &mut position);
            entry_ref.set_position(position);
        });
        emoji_row.append(&button);
    }
    content.append(&caption_entry);
    content.append(&emoji_row);

    let actions = GtkBox::new(Orientation::Horizontal, 8);
    actions.set_halign(Align::End);
    let add_more = Button::with_label("➕ Añadir");
    add_more.add_css_class("icon-btn");
    let cancel = Button::with_label("Cancelar");
    cancel.add_css_class("icon-btn");
    let send = Button::with_label("Enviar");
    send.add_css_class("send-btn");
    actions.append(&add_more);
    actions.append(&cancel);
    actions.append(&send);
    content.append(&actions);
    window.set_child(Some(&content));

    let pending: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(vec![path.clone()]));
    {
        let window = window.clone();
        let pending = Rc::clone(&pending);
        let caption_entry = caption_entry.clone();
        add_more.connect_clicked(move |_| {
            let dialog = FileDialog::builder().title("Añadir otro archivo").build();
            let window_ref = window.downgrade();
            let pending_ref = Rc::clone(&pending);
            let caption_ref = caption_entry.clone();
            dialog.open(
                Some(&window),
                None::<&gtk4::gio::Cancellable>,
                move |result| {
                    let Ok(file) = result else {
                        return;
                    };
                    let Some(path) = file.path() else {
                        return;
                    };
                    pending_ref.borrow_mut().push(path);
                    if let Some(window) = window_ref.upgrade() {
                        let count = pending_ref.borrow().len();
                        window.set_title(Some(&format!(
                            "Enviar multimedia · {count} archivos · Silfo"
                        )));
                        caption_ref.set_placeholder_text(Some("Comentario (se aplica a todos)"));
                    }
                },
            );
        });
    }
    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let pending = Rc::clone(&pending);
        let entry = caption_entry.clone();
        let as_file = as_file.clone();
        let on_send = Rc::clone(&on_send);
        send.connect_clicked(move |_| {
            let text = entry.text().trim().to_string();
            let files = pending.borrow().clone();
            for file in files {
                on_send(file, text.clone(), as_file.is_active());
            }
            window.close();
        });
    }

    window.present();
}

/// Selector de chat destino para reenviar un mensaje.
fn open_forward_selector(
    from_chat_id: &str,
    msg: &MockMessage,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
) {
    let window = Window::new();
    window.set_title(Some("Reenviar mensaje · Silfo"));
    window.set_default_size(380, 520);
    window.set_modal(true);
    let content = GtkBox::new(Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let title = Label::new(Some("Elige el chat destino"));
    title.add_css_class("chat-header-title");
    title.set_halign(Align::Start);
    content.append(&title);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    let list = GtkBox::new(Orientation::Vertical, 2);
    let snapshot = sessions.borrow().clone();
    for chat in snapshot {
        if chat.id == from_chat_id {
            continue;
        }
        let btn = Button::with_label(&format!("{} · {}", chat.contact_name, chat.service_name));
        btn.add_css_class("contact-card");
        let target = chat.id.clone();
        let from = ChatId::new(from_chat_id);
        let msg_id = msg.id.clone();
        let text = msg.text.clone();
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let window_ref = window.downgrade();
        btn.connect_clicked(move |_| {
            if target.starts_with("tg_") && !msg_id.is_zero() {
                let _ = tg_tx.send(TelegramCommand::ForwardMessage {
                    from_chat_id: from.clone(),
                    msg_id: msg_id.clone(),
                    to_chat_id: target.clone(),
                });
            } else if target.starts_with("sg_") {
                let _ = sg_tx.send(SignalCommand::SendMessage {
                    chat_id: target.clone(),
                    text: format!("↪ {text}"),
                    reply_to_msg_id: None,
                    reply_to_author: None,
                });
            }
            if let Some(window) = window_ref.upgrade() {
                window.close();
            }
        });
        list.append(&btn);
    }
    scroll.set_child(Some(&list));
    content.append(&scroll);
    window.set_child(Some(&content));
    window.present();
}

/// Guarda una copia del adjunto con el nombre que elija el usuario.
fn save_media_as(path: &Path, parent: Option<&Window>) {
    let dialog = FileDialog::builder()
        .title("Guardar como…")
        .initial_name(display_name(path))
        .build();
    let source = path.to_path_buf();
    dialog.save(parent, None::<&gtk4::gio::Cancellable>, move |result| {
        if let Ok(file) = result
            && let Some(destination) = file.path()
        {
            let _ = std::fs::copy(&source, &destination);
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_message_context_popover(
    chat_id: &str,
    msg: &MockMessage,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    compose_action: &Rc<RefCell<Option<ComposeAction>>>,
    target_entry: &Entry,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
    capabilities: BackendCapabilities,
) -> Popover {
    let pop = Popover::new();
    pop.add_css_class("tg-context-popover");
    pop.set_has_arrow(true);

    let vbox = GtkBox::new(Orientation::Vertical, 6);

    // 1. Píldora horizontal de reacciones rápidas (como el cliente oficial).
    let row1 = GtkBox::new(Orientation::Horizontal, 2);
    row1.add_css_class("reaction-pill-row");
    row1.set_sensitive(capabilities.reactions);
    let msg_id = msg.id.clone();

    for emoji_str in TELEGRAM_REACTION_EMOJIS.iter().take(8) {
        let ebtn = Button::with_label(emoji_str);
        ebtn.add_css_class("popover-emoji-btn");
        let cid_owned = ChatId::new(chat_id);
        let emoji_owned = (*emoji_str).to_string();
        let emoji_msg_id = msg_id.clone();
        let sessions_ref = Rc::clone(sessions);
        let tg_tx_ref = tg_cmd_tx.clone();
        let sg_tx_ref = sg_cmd_tx.clone();
        let author_owned = msg.author_id.clone();
        let pop_ref = pop.downgrade();
        ebtn.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            apply_reaction_locally_and_remote(
                &cid_owned,
                emoji_msg_id.clone(),
                author_owned.as_deref(),
                Some(&emoji_owned),
                &sessions_ref,
                &tg_tx_ref,
                &sg_tx_ref,
            );
        });
        row1.append(&ebtn);
    }
    vbox.append(&row1);

    if capabilities.reactions && !msg.reactions.is_empty() {
        let btn_clear_react = Button::with_label("✕ Quitar mi reacción");
        btn_clear_react.add_css_class("popover-menu-btn");
        let cid_owned = ChatId::new(chat_id);
        let clear_msg_id = msg_id.clone();
        let sessions_ref = Rc::clone(sessions);
        let tg_tx_ref = tg_cmd_tx.clone();
        let sg_tx_ref = sg_cmd_tx.clone();
        let author_owned = msg.author_id.clone();
        let pop_ref = pop.downgrade();
        btn_clear_react.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            apply_reaction_locally_and_remote(
                &cid_owned,
                clear_msg_id.clone(),
                author_owned.as_deref(),
                None,
                &sessions_ref,
                &tg_tx_ref,
                &sg_tx_ref,
            );
        });
        vbox.append(&btn_clear_react);
    }

    // 2. Responder a este mensaje
    let btn_reply = Button::with_label("↩ Responder");
    btn_reply.add_css_class("popover-menu-btn");
    {
        let cid_owned = ChatId::new(chat_id);
        let sender_owned = msg.sender.clone();
        let msg_author_id = msg.author_id.clone();
        let preview_owned = single_line_preview(&msg.preview_text);
        let reply_msg_id = msg_id.clone();
        let compose_ref = Rc::clone(compose_action);
        let entry_ref = target_entry.clone();
        let pop_ref = pop.downgrade();
        btn_reply.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            *compose_ref.borrow_mut() = Some(ComposeAction::Reply {
                chat_id: cid_owned.clone(),
                msg_id: reply_msg_id.clone(),
                sender: sender_owned.clone(),
                author_id: msg_author_id.clone(),
                preview: preview_owned.clone(),
            });
            entry_ref.grab_focus();
            trigger_refresh();
        });
    }
    vbox.append(&btn_reply);

    // 3. Editar mensaje (disponible para tus propios mensajes enviados)
    if capabilities.edits && msg.outgoing && !msg.text.is_empty() {
        let btn_edit = Button::with_label("✏️ Editar mensaje");
        btn_edit.add_css_class("popover-menu-btn");
        let cid_owned = ChatId::new(chat_id);
        let orig_text = msg.text.clone();
        let edit_msg_id = msg_id.clone();
        let compose_ref = Rc::clone(compose_action);
        let entry_ref = target_entry.clone();
        let pop_ref = pop.downgrade();
        btn_edit.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            *compose_ref.borrow_mut() = Some(ComposeAction::Edit {
                chat_id: cid_owned.clone(),
                msg_id: edit_msg_id.clone(),
                original_text: orig_text.clone(),
            });
            entry_ref.set_text(&orig_text);
            entry_ref.set_position(-1);
            entry_ref.grab_focus();
            trigger_refresh();
        });
        vbox.append(&btn_edit);
    }

    // 3b. Fijar / Desfijar el mensaje en el chat (servidor).
    if chat_id.starts_with("tg_") && !msg.id.is_zero() {
        let is_pinned = sessions
            .borrow()
            .iter()
            .find(|chat| chat.id == chat_id)
            .and_then(|chat| chat.pinned_msg_id.as_ref())
            .is_some_and(|pinned| pinned == &msg.id);
        let btn_pin_msg = Button::with_label(if is_pinned {
            "📌 Desfijar mensaje"
        } else {
            "📌 Fijar mensaje"
        });
        btn_pin_msg.add_css_class("popover-menu-btn");
        {
            let cid_owned = ChatId::new(chat_id);
            let pin_msg_id = msg_id.clone();
            let pin_preview = single_line_preview(&msg.preview_text);
            let sessions_ref = Rc::clone(sessions);
            let tg_tx_ref = tg_cmd_tx.clone();
            let pop_ref = pop.downgrade();
            btn_pin_msg.connect_clicked(move |_| {
                if let Some(pop) = pop_ref.upgrade() {
                    pop.popdown();
                }
                let next = (!is_pinned).then(|| pin_msg_id.clone());
                if let Some(chat) = sessions_ref
                    .borrow_mut()
                    .iter_mut()
                    .find(|chat| chat.id == cid_owned)
                {
                    if let Some(id) = next.clone() {
                        chat.pinned_messages = vec![(
                            id.clone(),
                            if pin_preview.is_empty() {
                                "Mensaje fijado".to_string()
                            } else {
                                pin_preview.clone()
                            },
                        )];
                        chat.pinned_preview = chat.pinned_messages.first().map(|(_, p)| p.clone());
                    } else {
                        chat.pinned_messages.retain(|(id, _)| id != &pin_msg_id);
                        chat.pinned_preview = chat.pinned_messages.first().map(|(_, p)| p.clone());
                    }
                    chat.pinned_msg_id = next.clone();
                }
                let _ = tg_tx_ref.send(TelegramCommand::SetPinnedMessage {
                    chat_id: cid_owned.clone(),
                    msg_id: next,
                });
                trigger_refresh();
            });
        }
        vbox.append(&btn_pin_msg);
    }

    // 3c. Guardar adjunto como…
    if msg.ttl_seconds.is_none()
        && let Some(path) = msg.image_path.as_deref()
    {
        let btn_save = Button::with_label("💾 Guardar como…");
        btn_save.add_css_class("popover-menu-btn");
        let path_owned = path.to_path_buf();
        let pop_ref = pop.downgrade();
        btn_save.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            save_media_as(&path_owned, None);
        });
        vbox.append(&btn_save);

        let btn_external = Button::with_label("↗ Abrir con otra app");
        btn_external.add_css_class("popover-menu-btn");
        let path_external = path.to_path_buf();
        let pop_ref = pop.downgrade();
        btn_external.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            let _ = Command::new("xdg-open").arg(&path_external).spawn();
        });
        vbox.append(&btn_external);
    }

    // 3d. Reenviar a otro chat
    if !msg.id.is_zero() && msg.ttl_seconds.is_none() {
        let btn_forward = Button::with_label("↪ Reenviar");
        btn_forward.add_css_class("popover-menu-btn");
        let cid_owned = chat_id.to_string();
        let msg_owned = msg.clone();
        let sessions_ref = Rc::clone(sessions);
        let tg_tx_ref = tg_cmd_tx.clone();
        let sg_tx_ref = sg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_forward.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            open_forward_selector(
                &cid_owned,
                &msg_owned,
                &sessions_ref,
                &tg_tx_ref,
                &sg_tx_ref,
            );
        });
        vbox.append(&btn_forward);
    }

    // 4. Copiar texto
    if !msg.text.is_empty() {
        let btn_copy = Button::with_label("📋 Copiar texto");
        btn_copy.add_css_class("popover-menu-btn");
        let txt_to_copy = msg.text.clone();
        let pop_ref = pop.downgrade();
        btn_copy.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            copy_text_to_clipboard(&txt_to_copy);
        });
        vbox.append(&btn_copy);
    }

    // 5. Eliminar mensaje
    let btn_del = Button::with_label("🗑 Eliminar mensaje");
    btn_del.add_css_class("popover-menu-btn");
    btn_del.add_css_class("popover-menu-danger");
    {
        let cid_owned = ChatId::new(chat_id);
        let del_msg_id = msg_id.clone();
        let is_outgoing = msg.outgoing;
        let sessions_ref = Rc::clone(sessions);
        let tg_tx_ref = tg_cmd_tx.clone();
        let sg_tx_ref = sg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_del.connect_clicked(move |_| {
            let labels: Vec<&str> = if is_outgoing && capabilities.delete_messages {
                vec!["Cancelar", "Solo para mí", "Para todos"]
            } else {
                vec!["Cancelar", "Eliminar"]
            };
            let dialog = AlertDialog::builder()
                .modal(true)
                .message("Eliminar mensaje")
                .detail("«Para todos» borra el mensaje también en el resto de dispositivos.")
                .buttons(labels)
                .default_button(0)
                .cancel_button(0)
                .build();
            // El callback de `choose` es FnOnce: hay que darle copias propias,
            // porque la señal del botón es Fn y no puede consumir las capturas.
            let pop_owned = pop_ref.clone();
            let sessions_owned = Rc::clone(&sessions_ref);
            let cid_inner = cid_owned.clone();
            let choose_msg_id = del_msg_id.clone();
            let tg_tx_owned = tg_tx_ref.clone();
            let sg_tx_owned = sg_tx_ref.clone();
            dialog.choose(
                None::<&gtk4::Window>,
                None::<&gtk4::gio::Cancellable>,
                move |result| {
                    let Ok(choice) = result else {
                        return;
                    };
                    let for_everyone = choice == 2;
                    if choice == 0 {
                        return;
                    }
                    if let Some(pop) = pop_owned.upgrade() {
                        pop.popdown();
                    }
                    if let Some(chat) = sessions_owned
                        .borrow_mut()
                        .iter_mut()
                        .find(|c| c.id == cid_inner)
                    {
                        chat.messages.retain(|m| m.id != choose_msg_id);
                        if chat.pinned_msg_id.as_ref() == Some(&choose_msg_id) {
                            chat.pinned_msg_id = None;
                        }
                    }
                    if for_everyone {
                        if cid_inner.starts_with("tg_") && !choose_msg_id.is_zero() {
                            let _ = tg_tx_owned.send(TelegramCommand::DeleteMessage {
                                chat_id: cid_inner.clone(),
                                msg_id: choose_msg_id.clone(),
                            });
                        }
                        if cid_inner.starts_with("sg_") && is_outgoing && !choose_msg_id.is_zero() {
                            let _ = sg_tx_owned.send(SignalCommand::DeleteMessage {
                                chat_id: cid_inner.clone(),
                                msg_id: choose_msg_id.clone(),
                            });
                        }
                    }
                    trigger_refresh();
                },
            );
        });
    }
    btn_del.set_sensitive(capabilities.delete_messages);
    if !capabilities.delete_messages {
        btn_del.set_tooltip_text(Some("Este servicio no permite eliminar mensajes"));
    }
    vbox.append(&btn_del);

    pop.set_child(Some(&vbox));
    pop
}

/// Muestra la imagen o sticker en un visor de Silfo, con opción de abrirla en otra app.
pub(crate) fn open_image_viewer(path: &Path) {
    let viewer = Window::new();
    viewer.set_title(Some("Visor de imagen · Silfo"));
    viewer.set_default_size(960, 720);

    let content = GtkBox::new(Orientation::Vertical, 10);
    content.add_css_class("media-viewer-surface");
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "imagen".to_string());
    let title = Label::new(Some(&name));
    title.add_css_class("chat-header-sub");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    content.append(&title);

    let actions = GtkBox::new(Orientation::Horizontal, 8);
    actions.set_halign(Align::End);
    let btn_open_external = Button::with_label("Abrir con otra app");
    btn_open_external.add_css_class("icon-btn");
    let btn_close = Button::with_label("Cerrar");
    btn_close.add_css_class("icon-btn");
    actions.append(&btn_open_external);
    actions.append(&btn_close);
    content.append(&actions);

    let picture = Picture::for_filename(path);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
    scroll.set_child(Some(&picture));
    content.append(&scroll);

    viewer.set_child(Some(&content));

    let path_owned = path.to_path_buf();
    btn_open_external.connect_clicked(move |_| {
        let _ = Command::new("xdg-open").arg(&path_owned).spawn();
    });
    let viewer_owned = viewer.clone();
    btn_close.connect_clicked(move |_| viewer_owned.close());
    viewer.present();
}

pub(crate) fn build_proportional_image_button(
    img_path: &Path,
    max_w: i32,
    max_h: i32,
    min_side: i32,
) -> Button {
    let (disp_w, disp_h) = compute_proportional_size(img_path, max_w, max_h, min_side);

    let img_btn = Button::new();
    img_btn.add_css_class("msg-image-btn");
    img_btn.set_halign(Align::Start);
    img_btn.set_valign(Align::Start);
    img_btn.set_overflow(Overflow::Hidden);
    img_btn.set_size_request(disp_w, disp_h);
    img_btn.set_tooltip_text(Some("Clic para abrir imagen en resolución original"));

    let pic = Picture::for_filename(img_path);
    pic.set_can_shrink(true);
    pic.set_size_request(disp_w, disp_h);
    img_btn.set_child(Some(&pic));

    let path_to_view = img_path.to_path_buf();
    img_btn.connect_clicked(move |_| {
        open_image_viewer(&path_to_view);
    });

    img_btn
}

/// Tarjeta multimedia para adjuntos aún no descargados: nombre, peso y acción explícita.
fn build_media_card(
    chat_id: &str,
    msg: &MockMessage,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    compact_mode: bool,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
) -> GtkBox {
    let card = GtkBox::new(Orientation::Vertical, 4);
    card.add_css_class("media-card");
    card.set_halign(Align::Start);
    card.set_size_request(if compact_mode { 230 } else { 300 }, -1);

    let icon = match msg.media_kind {
        MediaKind::Video => "🎞️",
        MediaKind::Audio => "🎵",
        MediaKind::Voice => "🎙️",
        MediaKind::Photo => "📷",
        MediaKind::Sticker => "✨",
        MediaKind::None => "📎",
    };
    let name = msg
        .media_name
        .clone()
        .unwrap_or_else(|| match msg.media_kind {
            MediaKind::Video => "Vídeo".to_string(),
            MediaKind::Audio => "Audio".to_string(),
            MediaKind::Voice => "Nota de voz".to_string(),
            MediaKind::Photo => "Foto".to_string(),
            MediaKind::Sticker => "Sticker".to_string(),
            MediaKind::None => "Archivo adjunto".to_string(),
        });
    let title = Label::new(Some(&format!("{icon} {name}")));
    title.add_css_class("media-title");
    title.set_halign(Align::Start);
    title.set_ellipsize(EllipsizeMode::End);
    title.set_max_width_chars(if compact_mode { 28 } else { 38 });

    let subtitle_text = if msg.media_state == MediaDownloadState::Failed {
        "No se pudo descargar".to_string()
    } else {
        // El estado activo se muestra una sola vez, en la acción inferior.
        // Repetirlo aquí producía «En cola…» y «Descargando…» a la vez.
        msg.media_size
            .map(human_size)
            .unwrap_or_else(|| "Esperando descarga".to_string())
    };
    let subtitle = Label::new(Some(&subtitle_text));
    subtitle.add_css_class("chat-header-sub");
    subtitle.set_halign(Align::Start);

    card.append(&title);
    card.append(&subtitle);

    let mut action: Option<(String, &str)> = None;
    match msg.media_state {
        MediaDownloadState::Failed => {
            action = Some(("↻ Reintentar".to_string(), "media-retry-btn"))
        }
        MediaDownloadState::Queued => action = Some(("⏳ En cola…".to_string(), "media-time")),
        MediaDownloadState::Downloading => {
            action = Some(("⏳ Descargando…".to_string(), "media-time"))
        }
        _ if chat_id.starts_with("tg_") && !msg.id.is_zero() => {
            action = Some(("⬇ Descargar".to_string(), "media-chip-btn"))
        }
        _ => {}
    }
    if let Some((label, class)) = action {
        if matches!(
            msg.media_state,
            MediaDownloadState::Downloading | MediaDownloadState::Queued
        ) {
            let waiting = Label::new(Some(&label));
            waiting.add_css_class(class);
            waiting.set_halign(Align::Start);
            card.append(&waiting);
        } else {
            let download = Button::with_label(&label);
            download.add_css_class(class);
            download.set_halign(Align::Start);
            let cid = ChatId::new(chat_id);
            let mid = msg.id.clone();
            let tx = tg_cmd_tx.clone();
            let sessions_ref = Rc::clone(sessions);
            download.connect_clicked(move |btn| {
                btn.set_label("Descargando…");
                btn.set_sensitive(false);
                if let Some(chat) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid)
                    && let Some(message) =
                        chat.messages.iter_mut().find(|message| message.id == mid)
                {
                    message.media_state = MediaDownloadState::Downloading;
                }
                let _ = tx.send(TelegramCommand::DownloadMessageMedia {
                    chat_id: cid.clone(),
                    msg_id: mid.clone(),
                });
                trigger_refresh();
            });
            card.append(&download);
        }
    }

    card
}

thread_local! {
    /// Última firma pintada y estado mínimo para reconciliar por identidad.
    /// Mientras la lista solo crezca, los widgets existentes se conservan: un
    /// vídeo reproduciéndose no se destruye al llegar un mensaje nuevo.
    static RENDER_STATE: RefCell<HashMap<usize, RenderedHistory>> =
        RefCell::new(HashMap::new());
    /// Registro `MessageId → Widget` por contenedor, para saltar al mensaje
    /// fijado con su posición real en vez de estimar por porcentaje de scroll.
    static MESSAGE_WIDGETS: RefCell<HashMap<usize, HashMap<MessageId, Widget>>> =
        RefCell::new(HashMap::new());
}

#[derive(Clone)]
struct RenderedHistory {
    signature: u64,
    anchor: Option<Widget>,
    chat_id: String,
    compact_mode: bool,
    divider: Option<i64>,
    read_outbox_max_id: i64,
    message_ids: Vec<MessageId>,
    last_date: Option<String>,
    divider_inserted: bool,
}

/// Widget que representa un mensaje dentro del contenedor de historial.
pub(crate) fn widget_for_message(container: &GtkBox, message_id: &MessageId) -> Option<Widget> {
    let key = container.as_ptr() as usize;
    MESSAGE_WIDGETS.with(|registry| {
        registry
            .borrow()
            .get(&key)
            .and_then(|map| map.get(message_id).cloned())
    })
}

/// Huella barata de todo lo que afecta a la pintura del historial. Si no cambia,
/// `populate_messages_container` no reconstruye nada.
fn messages_render_signature(
    chat_id: &str,
    messages: &[MockMessage],
    compact_mode: bool,
    unread_divider_max_id: Option<i64>,
    read_outbox_max_id: i64,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    chat_id.hash(&mut hasher);
    compact_mode.hash(&mut hasher);
    unread_divider_max_id.hash(&mut hasher);
    read_outbox_max_id.hash(&mut hasher);
    messages.len().hash(&mut hasher);
    for message in messages {
        message.id.hash(&mut hasher);
        message.sender.hash(&mut hasher);
        message.text.hash(&mut hasher);
        message.markup_text.hash(&mut hasher);
        message.preview_text.hash(&mut hasher);
        message.time.hash(&mut hasher);
        message.outgoing.hash(&mut hasher);
        message.edited.hash(&mut hasher);
        message.reply_to_id.hash(&mut hasher);
        message.reply_to_preview.hash(&mut hasher);
        message.image_path.hash(&mut hasher);
        message.media_kind.hash(&mut hasher);
        message.media_state.hash(&mut hasher);
        message.is_sticker.hash(&mut hasher);
        message.grouped_id.hash(&mut hasher);
        message.views.hash(&mut hasher);
        message.reactions.hash(&mut hasher);
        message.my_reaction.hash(&mut hasher);
        message.ttl_seconds.hash(&mut hasher);
        message.media_size.hash(&mut hasher);
        message.media_name.hash(&mut hasher);
        message.ephemeral_consumed.hash(&mut hasher);
    }
    hasher.finish()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn populate_messages_container(
    container: &GtkBox,
    chat_id: &str,
    messages: &[MockMessage],
    unread_divider_max_id: Option<i64>,
    read_outbox_max_id: i64,
    compact_mode: bool,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    compose_action: &Rc<RefCell<Option<ComposeAction>>>,
    target_entry: &Entry,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
    on_message_click: Option<Rc<dyn Fn(MessageId)>>,
) -> Option<Widget> {
    let signature = messages_render_signature(
        chat_id,
        messages,
        compact_mode,
        unread_divider_max_id,
        read_outbox_max_id,
    );
    let container_key = container.as_ptr() as usize;
    let previous = RENDER_STATE.with(|state| state.borrow().get(&container_key).cloned());
    if let Some(previous) = &previous {
        if previous.signature == signature {
            // Nada visible cambió: no se destruye ni se recrea ningún widget.
            return previous.anchor.clone();
        }

        // Reconciliación por identidad: si el historial solo creció y el último
        // grupo anterior no se fusiona con el primero nuevo, se añaden solo las
        // burbujas nuevas. Los reproductores existentes sobreviven al refresco.
        let old_len = previous.message_ids.len();
        let old_last_group = previous
            .message_ids
            .last()
            .and_then(|id| messages.iter().find(|m| &m.id == id))
            .and_then(|m| m.grouped_id);
        let new_first_group = messages.get(old_len).and_then(|m| m.grouped_id);
        let can_append = previous.chat_id == chat_id
            && previous.compact_mode == compact_mode
            && previous.divider == unread_divider_max_id
            && previous.read_outbox_max_id == read_outbox_max_id
            && old_len < messages.len()
            && previous
                .message_ids
                .iter()
                .eq(messages.iter().take(old_len).map(|m| &m.id))
            && (new_first_group != old_last_group || old_last_group.is_none());

        if can_append {
            let mut last_date = previous.last_date.clone();
            let mut divider_inserted = previous.divider_inserted;
            let mut anchor = previous.anchor.clone();
            let mut i = old_len;

            while i < messages.len() {
                let first = &messages[i];
                let mut group_end = i + 1;
                if let Some(gid) = first.grouped_id {
                    while group_end < messages.len() && messages[group_end].grouped_id == Some(gid)
                    {
                        group_end += 1;
                    }
                }
                let slice = &messages[i..group_end];

                if let Some(date) = slice[0].time.split_once(" · ").map(|(_, date)| date)
                    && last_date.as_deref() != Some(date)
                {
                    let sep = Label::new(Some(&format!("── {date} ──")));
                    sep.add_css_class("date-separator");
                    sep.set_halign(Align::Center);
                    container.append(&sep);
                    last_date = Some(date.to_string());
                }

                if !divider_inserted && let Some(max_read_id) = unread_divider_max_id {
                    let is_unread_block = slice
                        .iter()
                        .any(|m| !m.outgoing && m.id.as_i64() > max_read_id);
                    if is_unread_block {
                        divider_inserted = true;
                        let div_lbl = Label::new(Some("── Mensajes no leídos ──"));
                        div_lbl.add_css_class("unread-divider-bar");
                        div_lbl.set_halign(Align::Center);
                        container.append(&div_lbl);
                        anchor = Some(div_lbl.upcast::<Widget>());
                    }
                }

                let w = build_message_or_album_widget(
                    chat_id,
                    slice,
                    read_outbox_max_id,
                    compact_mode,
                    sessions,
                    compose_action,
                    target_entry,
                    tg_cmd_tx,
                    sg_cmd_tx,
                    on_message_click.clone(),
                );
                container.append(&w);
                MESSAGE_WIDGETS.with(|registry| {
                    let mut registry = registry.borrow_mut();
                    let map = registry.entry(container_key).or_default();
                    for message in slice {
                        map.insert(message.id.clone(), w.clone());
                    }
                });
                i = group_end;
            }

            RENDER_STATE.with(|state| {
                state.borrow_mut().insert(
                    container_key,
                    RenderedHistory {
                        signature,
                        anchor: anchor.clone(),
                        chat_id: chat_id.to_string(),
                        compact_mode,
                        divider: unread_divider_max_id,
                        read_outbox_max_id,
                        message_ids: messages.iter().map(|m| m.id.clone()).collect(),
                        last_date,
                        divider_inserted,
                    },
                );
            });
            return anchor;
        }
    }

    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    MESSAGE_WIDGETS.with(|registry| {
        registry.borrow_mut().remove(&container_key);
    });

    if chat_id.starts_with("sg_") && !messages.is_empty() {
        let load_older = Button::with_label("⬆ Cargar mensajes anteriores");
        load_older.add_css_class("icon-btn");
        load_older.set_halign(Align::Center);
        let cid = ChatId::new(chat_id);
        let before_id = messages[0].id.clone();
        let sg_tx = sg_cmd_tx.clone();
        load_older.connect_clicked(move |_| {
            let _ = sg_tx.send(SignalCommand::LoadOlderHistory {
                chat_id: cid.clone(),
                before_id: before_id.clone(),
                limit: 20,
            });
        });
        container.append(&load_older);
    }

    let mut divider_inserted = false;
    let mut unread_anchor_widget: Option<Widget> = None;
    let mut last_date: Option<String> = None;

    let mut i = 0usize;
    while i < messages.len() {
        let first = &messages[i];
        let mut group_end = i + 1;

        if let Some(gid) = first.grouped_id {
            while group_end < messages.len() && messages[group_end].grouped_id == Some(gid) {
                group_end += 1;
            }
        }

        let slice = &messages[i..group_end];

        if let Some(date) = slice[0].time.split_once(" · ").map(|(_, date)| date)
            && last_date.as_deref() != Some(date)
        {
            let sep = Label::new(Some(&format!("── {date} ──")));
            sep.add_css_class("date-separator");
            sep.set_halign(Align::Center);
            container.append(&sep);
            last_date = Some(date.to_string());
        }

        if !divider_inserted && let Some(max_read_id) = unread_divider_max_id {
            let is_unread_block = slice
                .iter()
                .any(|m| !m.outgoing && m.id.as_i64() > max_read_id);
            if is_unread_block {
                divider_inserted = true;
                let div_lbl = Label::new(Some("── Mensajes no leídos ──"));
                div_lbl.add_css_class("unread-divider-bar");
                div_lbl.set_halign(Align::Center);
                container.append(&div_lbl);
                unread_anchor_widget = Some(div_lbl.upcast::<Widget>());
            }
        }

        let w = build_message_or_album_widget(
            chat_id,
            slice,
            read_outbox_max_id,
            compact_mode,
            sessions,
            compose_action,
            target_entry,
            tg_cmd_tx,
            sg_cmd_tx,
            on_message_click.clone(),
        );
        container.append(&w);
        MESSAGE_WIDGETS.with(|registry| {
            let mut registry = registry.borrow_mut();
            let map = registry.entry(container_key).or_default();
            for message in slice {
                map.insert(message.id.clone(), w.clone());
            }
        });
        i = group_end;
    }

    RENDER_STATE.with(|state| {
        state.borrow_mut().insert(
            container_key,
            RenderedHistory {
                signature,
                anchor: unread_anchor_widget.clone(),
                chat_id: chat_id.to_string(),
                compact_mode,
                divider: unread_divider_max_id,
                read_outbox_max_id,
                message_ids: messages.iter().map(|m| m.id.clone()).collect(),
                last_date,
                divider_inserted,
            },
        );
    });
    unread_anchor_widget
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_message_or_album_widget(
    chat_id: &str,
    group: &[MockMessage],
    read_outbox_max_id: i64,
    compact_mode: bool,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    compose_action: &Rc<RefCell<Option<ComposeAction>>>,
    target_entry: &Entry,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
    on_message_click: Option<Rc<dyn Fn(MessageId)>>,
) -> Widget {
    let primary = &group[0];
    let caption_msg = group
        .iter()
        .find(|m| !m.markup_text.is_empty())
        .unwrap_or(primary);
    let react_source = group
        .iter()
        .find(|m| !m.reactions.is_empty() || m.views.is_some())
        .unwrap_or(caption_msg);

    let row = GtkBox::new(Orientation::Vertical, 2);
    let bubble = GtkBox::new(Orientation::Vertical, 5);

    if primary.outgoing {
        row.set_halign(Align::End);
        bubble.add_css_class("msg-outgoing");
    } else {
        row.set_halign(Align::Start);
        bubble.add_css_class("msg-incoming");
    }

    // 0. Cita de mensaje respondido (`reply_to_preview`), si existe
    if let Some(reply_prev) = caption_msg.reply_to_preview.as_deref() {
        let quote_lbl = Label::new(Some(&format!("↩ {}", reply_prev)));
        quote_lbl.add_css_class("msg-reply-quote");
        quote_lbl.set_halign(Align::Start);
        quote_lbl.set_single_line_mode(true);
        quote_lbl.set_ellipsize(EllipsizeMode::End);
        quote_lbl.set_max_width_chars(if compact_mode { 30 } else { 46 });
        bubble.append(&quote_lbl);
    }

    // 1. Multimedia: efímera protegida, reproductor integrado o tarjeta descargable.
    //
    // La ruta guardada puede apuntar a un archivo podado desde la última sesión.
    // Se valida aquí: una ruta muerta equivale a «sin caché» y debe mostrar la
    // tarjeta de descarga, no una burbuja vacía.
    let media_path = caption_msg.image_path.as_deref().filter(|path| {
        if matches!(
            caption_msg.media_kind,
            MediaKind::Photo | MediaKind::Sticker
        ) {
            is_renderable_image_file(path)
        } else {
            path.is_file()
        }
    });
    if caption_msg.ephemeral_consumed {
        let burned = Label::new(Some("🔥 Multimedia caducado"));
        burned.add_css_class("media-expired");
        burned.set_halign(Align::Start);
        bubble.append(&burned);
    } else if MessageExpiration::from_ttl(caption_msg.ttl_seconds).is_ephemeral() {
        let expiration = MessageExpiration::from_ttl(caption_msg.ttl_seconds);
        let cid_owned = ChatId::new(chat_id);
        let msg_owned = caption_msg.id.clone();
        let action_label = match expiration {
            MessageExpiration::ViewOnce => "🔥 Ver una sola vez".to_string(),
            MessageExpiration::Timed(seconds) => format!("🔥 Ver · {seconds}s"),
            MessageExpiration::Normal => unreachable!(),
        };
        if let Some(path) = media_path {
            let open = Button::with_label(&action_label);
            open.add_css_class("media-ephemeral-btn");
            open.set_halign(Align::Start);
            open.set_tooltip_text(Some(expiration.badge()));
            let path_owned = path.to_path_buf();
            let sessions_ref = Rc::clone(sessions);
            let tg_tx_ref = tg_cmd_tx.clone();
            let media_kind = caption_msg.media_kind;
            let consumed_cb: Rc<dyn Fn()> = Rc::new(move || {
                if let Some(chat) = sessions_ref
                    .borrow_mut()
                    .iter_mut()
                    .find(|chat| chat.id == cid_owned)
                    && let Some(message) = chat
                        .messages
                        .iter_mut()
                        .find(|message| message.id == msg_owned)
                {
                    message.ephemeral_consumed = true;
                    message.image_path = None;
                }
                if cid_owned.starts_with("tg_") {
                    let _ = tg_tx_ref.send(TelegramCommand::ConsumeEphemeral {
                        chat_id: cid_owned.clone(),
                        msg_id: msg_owned.clone(),
                    });
                }
                trigger_refresh();
            });
            let path_for_view = path_owned.clone();
            open.connect_clicked(move |button| {
                // Bloquear la interacción mientras se abre/consume: evita dobles
                // aperturas y deja claro que la acción está en curso.
                button.set_sensitive(false);
                button.set_label("Abriendo…");
                open_ephemeral_viewer(
                    &path_for_view,
                    expiration,
                    media_kind,
                    Rc::clone(&consumed_cb),
                );
            });
            bubble.append(&open);
        } else {
            let label = if caption_msg.media_state == MediaDownloadState::Failed {
                format!("{action_label} · Reintentar")
            } else {
                format!("{action_label} (descargar)")
            };
            let busy = matches!(
                caption_msg.media_state,
                MediaDownloadState::Downloading | MediaDownloadState::Queued
            );
            if busy {
                let waiting = Label::new(Some(
                    if caption_msg.media_state == MediaDownloadState::Queued {
                        "⏳ En cola…"
                    } else {
                        "⏳ Descargando…"
                    },
                ));
                waiting.add_css_class("media-time");
                waiting.set_halign(Align::Start);
                bubble.append(&waiting);
            } else {
                let download = Button::with_label(&label);
                download.add_css_class("media-ephemeral-btn");
                download.set_halign(Align::Start);
                let tx = tg_cmd_tx.clone();
                let sessions_ref = Rc::clone(sessions);
                download.connect_clicked(move |button| {
                    button.set_sensitive(false);
                    button.set_label("Descargando…");
                    if let Some(chat) = sessions_ref
                        .borrow_mut()
                        .iter_mut()
                        .find(|chat| chat.id == cid_owned)
                        && let Some(message) = chat
                            .messages
                            .iter_mut()
                            .find(|message| message.id == msg_owned)
                    {
                        message.media_state = MediaDownloadState::Downloading;
                    }
                    let _ = tx.send(TelegramCommand::DownloadMessageMedia {
                        chat_id: cid_owned.clone(),
                        msg_id: msg_owned.clone(),
                    });
                    trigger_refresh();
                });
                bubble.append(&download);
            }
        }
    } else {
        let photos: Vec<(&Path, bool)> = group
            .iter()
            .filter_map(|m| {
                m.image_path
                    .as_deref()
                    .filter(|p| is_renderable_image_file(p))
                    .map(|p| (p, m.is_sticker))
            })
            .collect();

        if photos.len() == 1 {
            let (img_path, is_stk) = photos[0];
            let (max_w, max_h) = if is_stk {
                (156, 156)
            } else if compact_mode {
                (270, 340)
            } else {
                (360, 440)
            };
            let img_btn = build_proportional_image_button(img_path, max_w, max_h, 90);
            bubble.append(&img_btn);
        } else if photos.len() > 1 {
            let album_box = GtkBox::new(Orientation::Vertical, 4);
            let total = photos.len();
            let top_count = if total == 5 || total == 2 || total == 4 {
                2
            } else {
                total.min(3)
            };

            let row_max_w = if compact_mode { 276 } else { 390 };

            let mut idx = 0usize;
            let mut first_row = true;
            while idx < total {
                let cols = if first_row {
                    top_count
                } else {
                    (total - idx).min(3)
                };
                first_row = false;

                let row_box = GtkBox::new(Orientation::Horizontal, 4);
                let cell_max_w = ((row_max_w - ((cols as i32 - 1) * 4)) / (cols as i32)).max(84);
                let cell_max_h = if compact_mode { 190 } else { 250 };

                for (path, _) in &photos[idx..(idx + cols)] {
                    let btn = build_proportional_image_button(path, cell_max_w, cell_max_h, 80);
                    row_box.append(&btn);
                }
                album_box.append(&row_box);
                idx += cols;
            }
            bubble.append(&album_box);
        } else {
            match (media_path, caption_msg.media_kind) {
                (Some(path), MediaKind::Video) => {
                    let (max_w, max_h) = if compact_mode { (280, 180) } else { (390, 240) };
                    bubble.append(&build_video_player(path, max_w, max_h));
                }
                (Some(path), MediaKind::Audio | MediaKind::Voice) => {
                    bubble.append(&build_audio_player(path, caption_msg.media_kind));
                }
                (None, kind)
                    if kind != MediaKind::None
                        || caption_msg.media_name.is_some()
                        || caption_msg.media_size.is_some() =>
                {
                    bubble.append(&build_media_card(
                        chat_id,
                        caption_msg,
                        tg_cmd_tx,
                        compact_mode,
                        sessions,
                    ));
                }
                _ => {}
            }
        }
    }

    // 2. Texto del mensaje con enlaces clicables
    if !caption_msg.markup_text.is_empty() {
        let txt = Label::new(None);
        txt.add_css_class("msg-text-label");
        txt.set_use_markup(true);
        txt.set_markup(&caption_msg.markup_text);
        txt.set_halign(Align::Start);
        txt.set_wrap(true);
        txt.set_selectable(true);
        txt.set_max_width_chars(if compact_mode { 34 } else { 52 });

        txt.connect_activate_link(|_, uri| {
            let _ = Command::new("xdg-open").arg(uri).spawn();
            glib::Propagation::Stop
        });

        bubble.append(&txt);
    }

    // 3. Barra inferior limpia: SOLO reacciones existentes + botón `😊 ⋯` (bajo demanda) + metadatos
    let footer_row = GtkBox::new(Orientation::Horizontal, 6);
    footer_row.set_valign(Align::Center);

    let reacts_box = GtkBox::new(Orientation::Horizontal, 4);
    reacts_box.set_hexpand(true);
    reacts_box.set_halign(Align::Start);

    let target_msg_id = react_source.id.clone();
    for (emoji, count) in react_source.reactions.iter().take(6) {
        let pill_msg_id = target_msg_id.clone();
        let pill = Button::with_label(&format!("{} {}", emoji, format_compact_count(*count)));
        pill.add_css_class("reaction-pill");
        pill.set_tooltip_text(Some("Clic para reaccionar con este emoji"));

        let cid_owned = ChatId::new(chat_id);
        let emoji_owned = emoji.clone();
        let sessions_ref = Rc::clone(sessions);
        let tg_tx_ref = tg_cmd_tx.clone();
        let sg_tx_ref = sg_cmd_tx.clone();
        let author_owned = react_source.author_id.clone();
        pill.connect_clicked(move |_| {
            apply_reaction_locally_and_remote(
                &cid_owned,
                pill_msg_id.clone(),
                author_owned.as_deref(),
                Some(&emoji_owned),
                &sessions_ref,
                &tg_tx_ref,
                &sg_tx_ref,
            );
        });
        reacts_box.append(&pill);
    }

    // El menú se abre solo con clic derecho sobre la burbuja (sin botón permanente).
    let msg_popover = build_message_context_popover(
        chat_id,
        caption_msg,
        sessions,
        compose_action,
        target_entry,
        tg_cmd_tx,
        sg_cmd_tx,
        backends::capabilities(
            backends::kind_from_chat_id(chat_id).unwrap_or(BackendKind::Telegram),
        ),
    );

    // El popover debe pertenecer al árbol de widgets: si solo se guarda un
    // `WeakRef`, sale de ámbito y GTK lo destruye antes de mostrarlo. Se
    // emparenta con la burbuja y se posiciona en el cursor.
    msg_popover.set_parent(&bubble);
    msg_popover.set_has_arrow(true);
    let rclick_msg = GestureClick::builder().button(3).build();
    rclick_msg.set_propagation_phase(gtk4::PropagationPhase::Capture);
    rclick_msg.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        let rect = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
        msg_popover.set_pointing_to(Some(&rect));
        msg_popover.set_position(gtk4::PositionType::Bottom);
        msg_popover.popup();
    });
    bubble.add_controller(rclick_msg);

    let views_prefix = if let Some(v) = react_source.views {
        format!("👁 {} · ", format_compact_count(v))
    } else {
        String::new()
    };

    let is_group = sessions
        .borrow()
        .iter()
        .find(|chat| chat.id == chat_id)
        .is_some_and(|chat| chat.category == crate::model::ChatCategory::GroupOrChannel);
    let sender_part = if is_group {
        format!("{} · ", caption_msg.sender)
    } else {
        String::new()
    };
    let edited_tag = if caption_msg.edited {
        " · editado"
    } else {
        ""
    };

    let meta = Label::new(Some(&format!(
        "{}{}{}{}",
        views_prefix, sender_part, caption_msg.time, edited_tag
    )));
    meta.add_css_class("msg-meta");
    meta.set_halign(Align::End);

    footer_row.append(&reacts_box);
    footer_row.append(&meta);

    if caption_msg.outgoing {
        let (status, css, tooltip) = if caption_msg.id.is_zero() {
            ("🕒", "msg-status-sending", "Enviando…")
        } else if caption_msg.id.as_i64() <= read_outbox_max_id {
            ("✓✓", "msg-status-read", "Leído")
        } else {
            ("✓", "msg-status-sent", "Entregado al servidor")
        };
        let status_lbl = Label::new(Some(status));
        status_lbl.add_css_class("msg-status");
        status_lbl.add_css_class(css);
        status_lbl.set_tooltip_text(Some(tooltip));
        footer_row.append(&status_lbl);
    }

    bubble.append(&footer_row);
    row.append(&bubble);
    // En modo resultados de búsqueda, pulsar la burbuja lleva al mensaje real
    // con su contexto (misma navegación que un fijado).
    if let Some(on_click) = on_message_click {
        let target = caption_msg.id.clone();
        let click = GestureClick::new();
        click.set_propagation_phase(gtk4::PropagationPhase::Bubble);
        click.connect_released(move |_, _, _, _| {
            if !target.is_zero() {
                on_click(target.clone());
            }
        });
        row.add_controller(click);
    }
    row.upcast::<Widget>()
}

pub(crate) fn apply_reaction_locally_and_remote(
    chat_id: &str,
    msg_id: MessageId,
    author_id: Option<&str>,
    emoji_opt: Option<&str>,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
) {
    fn take_reaction(reactions: &mut Vec<(String, i32)>, emoji: &str) {
        if let Some(pos) = reactions.iter().position(|(e, _)| e == emoji) {
            if reactions[pos].1 > 1 {
                reactions[pos].1 -= 1;
            } else {
                reactions.remove(pos);
            }
        }
    }

    let mut removed_emoji = None;
    // Emoji que se enviará al servicio: `None` cuando la acción es quitar.
    let mut remote_emoji = emoji_opt;
    {
        let mut list = sessions.borrow_mut();
        if let Some(chat) = list.iter_mut().find(|c| c.id == chat_id)
            && let Some(m) = chat.messages.iter_mut().find(|m| m.id == msg_id)
        {
            match emoji_opt {
                Some(emoji) => {
                    if m.my_reaction.as_deref() == Some(emoji) {
                        // Mismo emoji: el clic lo retira.
                        take_reaction(&mut m.reactions, emoji);
                        m.my_reaction = None;
                        removed_emoji = Some(emoji.to_string());
                        remote_emoji = None;
                    } else {
                        if let Some(previous) = m.my_reaction.take() {
                            take_reaction(&mut m.reactions, &previous);
                        }
                        if let Some((_, count)) = m.reactions.iter_mut().find(|(e, _)| e == emoji) {
                            *count += 1;
                        } else {
                            m.reactions.push((emoji.to_string(), 1));
                        }
                        m.my_reaction = Some(emoji.to_string());
                    }
                }
                None => {
                    if let Some(previous) = m.my_reaction.take() {
                        take_reaction(&mut m.reactions, &previous);
                        removed_emoji = Some(previous);
                    }
                }
            }
        }
    }
    if chat_id.starts_with("tg_") && !msg_id.is_zero() {
        let _ = tg_cmd_tx.send(TelegramCommand::SendReaction {
            chat_id: ChatId::new(chat_id),
            msg_id: msg_id.clone(),
            emoji: remote_emoji.map(|s| s.to_string()),
        });
    }
    if chat_id.starts_with("sg_") && !msg_id.is_zero() {
        if let Some(emoji) = remote_emoji {
            let _ = sg_cmd_tx.send(SignalCommand::SendReaction {
                chat_id: ChatId::new(chat_id),
                msg_id,
                author: author_id.map(str::to_string),
                emoji: emoji.to_string(),
                remove: false,
            });
        } else if let Some(emoji) = removed_emoji {
            let _ = sg_cmd_tx.send(SignalCommand::SendReaction {
                chat_id: ChatId::new(chat_id),
                msg_id,
                author: author_id.map(str::to_string),
                emoji,
                remove: true,
            });
        }
    }
    trigger_refresh();
}
