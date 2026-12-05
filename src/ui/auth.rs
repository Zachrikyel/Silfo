//! Pantallas de vinculación de servicios (QR y 2FA).

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Button, Entry, Image, Label, Orientation, Stack};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;
use tokio::sync::mpsc as tokio_mpsc;

use crate::accounts::{AccountState, AccountStore};
use crate::backends;
use crate::backends::signal::SignalCommand;
use crate::backends::telegram::TelegramCommand;
use crate::backends::{BackendDescriptor, BackendKind, BackendStatus, descriptor};
use crate::model::{ChatId, ChatSession};
use crate::ui::BackendHandles;
use crate::ui::trigger_refresh;

pub(crate) fn auth_page_name(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Telegram => "auth_telegram",
        BackendKind::Signal => "auth_signal",
        BackendKind::WhatsApp => "auth_whatsapp",
        BackendKind::WhatsAppBusiness => "auth_whatsapp_business",
        BackendKind::Messenger => "auth_messenger",
        BackendKind::Discord => "auth_discord",
        #[cfg(test)]
        BackendKind::Mock => "auth_mock",
    }
}

/// Controles de conexión propios de un servicio.
///
/// Telegram y Signal ya no comparten tarjeta QR: cada panel actualiza solo sus
/// widgets, así un evento de un motor no puede pisar el estado del otro.
#[derive(Clone)]
pub(crate) struct AuthPanel {
    pub(crate) status_badge: Label,
    pub(crate) feedback_lbl: Label,
    pub(crate) qr_frame: GtkBox,
    pub(crate) qr_image: Image,
    pub(crate) qr_countdown_lbl: Label,
    pub(crate) expires_at: Rc<RefCell<Option<Instant>>>,
    pub(crate) pass_row: Option<GtkBox>,
    pub(crate) action_btn: Button,
    pub(crate) logout_btn: Button,
}

pub(crate) fn paint_status_badge(badge: &Label, text: &str, css: &str) {
    badge.set_text(text);
    for class in ["status-pill-ok", "status-pill-warn", "status-pill-error"] {
        badge.remove_css_class(class);
    }
    badge.add_css_class(css);
}

impl AuthPanel {
    pub(crate) fn hide_qr(&self) {
        self.qr_frame.set_visible(false);
        self.expires_at.borrow_mut().take();
        if let Some(row) = &self.pass_row {
            row.set_visible(false);
        }
    }
}

pub(crate) fn auth_help_text(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Telegram => {
            "1. Abre Telegram en tu móvil. 2. Ajustes → Dispositivos vinculados → Vincular dispositivo de escritorio. 3. Escanea el código. Si tu cuenta usa 2FA, confirma la contraseña. No hace falta número ni código SMS."
        }
        BackendKind::Signal => {
            "1. Abre Signal en tu móvil. 2. Ajustes → Dispositivos vinculados → Vincular nuevo dispositivo. 3. Escanea el código. Silfo no pide tu número ni códigos SMS. Para traer historial anterior, instala Signal Desktop oficial y elige «Transferir historial de mensajes» al vincularlo."
        }
        _ => "",
    }
}

/// Construye el panel de conexión de un servicio implementado.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_auth_panel(
    desc: &'static BackendDescriptor,
    accounts: &Rc<RefCell<AccountStore>>,
    handles: &BackendHandles,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    active_window_chat_id: &Rc<RefCell<Option<ChatId>>>,
    active_bubble_chat_id: &Rc<RefCell<Option<ChatId>>>,
    app_stack: &glib::WeakRef<Stack>,
    right_stack: &glib::WeakRef<Stack>,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
) -> Option<(GtkBox, AuthPanel)> {
    if desc.status != BackendStatus::Implemented {
        return None;
    }
    let kind = desc.kind;

    let card = GtkBox::new(Orientation::Vertical, 12);
    card.add_css_class("sync-card");

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title = Label::new(Some(match kind {
        BackendKind::Telegram => "✈️ Telegram",
        BackendKind::Signal => "🔒 Signal",
        other => descriptor(other).name,
    }));
    title.add_css_class("chat-header-title");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    let status_badge = Label::new(Some("Sin conectar"));
    status_badge.add_css_class("status-pill-warn");
    header.append(&title);
    header.append(&status_badge);
    card.append(&header);

    let help = Label::new(Some(auth_help_text(kind)));
    help.add_css_class("chat-header-sub");
    help.set_halign(Align::Start);
    help.set_wrap(true);
    card.append(&help);

    let action_row = GtkBox::new(Orientation::Horizontal, 8);
    let action_btn = Button::with_label("Iniciar sesión");
    action_btn.add_css_class("send-btn");
    let logout_btn = Button::with_label("Cerrar sesión");
    logout_btn.add_css_class("icon-btn");
    logout_btn.set_sensitive(false);
    action_row.append(&action_btn);
    action_row.append(&logout_btn);
    card.append(&action_row);

    let qr_frame = GtkBox::new(Orientation::Vertical, 8);
    qr_frame.add_css_class("qr-frame");
    qr_frame.set_halign(Align::Center);
    qr_frame.set_visible(false);
    let qr_image = Image::new();
    qr_image.set_pixel_size(240);
    qr_image.add_css_class("qr-image");
    qr_frame.append(&qr_image);
    let qr_countdown_lbl = Label::new(Some("Preparando código..."));
    qr_countdown_lbl.add_css_class("chat-header-sub");
    qr_frame.append(&qr_countdown_lbl);
    card.append(&qr_frame);

    let qr_actions = GtkBox::new(Orientation::Horizontal, 8);
    qr_actions.set_halign(Align::Center);
    let btn_refresh = Button::with_label("Generar nuevo código");
    btn_refresh.add_css_class("icon-btn");
    let btn_cancel = Button::with_label("Cancelar");
    btn_cancel.add_css_class("icon-btn");
    qr_actions.append(&btn_refresh);
    qr_actions.append(&btn_cancel);
    card.append(&qr_actions);

    // Solo Telegram admite contraseña 2FA tras escanear el QR.
    let (pass_row, _entry_2fa) = if kind == BackendKind::Telegram {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.set_visible(false);
        let entry = Entry::new();
        entry.set_placeholder_text(Some("Contraseña de verificación en dos pasos (2FA)"));
        entry.add_css_class("msg-entry");
        entry.set_visibility(false);
        entry.set_hexpand(true);
        let toggle = Button::with_label("👁");
        toggle.add_css_class("icon-btn");
        toggle.set_tooltip_text(Some("Mostrar / ocultar contraseña 2FA"));
        let verify = Button::with_label("Confirmar 2FA");
        verify.add_css_class("send-btn");
        row.append(&entry);
        row.append(&toggle);
        row.append(&verify);
        card.append(&row);

        {
            let entry_ref = entry.clone();
            toggle.connect_clicked(move |_| {
                let visible = gtk4::prelude::EntryExt::is_visible(&entry_ref);
                entry_ref.set_visibility(!visible);
            });
        }
        {
            let entry_ref = entry.clone();
            let tg_tx = tg_cmd_tx.clone();
            let submit = move || {
                let password = entry_ref.text().to_string();
                if password.trim().is_empty() {
                    return;
                }
                let _ = tg_tx.send(TelegramCommand::SubmitPassword { password });
            };
            let submit_click = submit.clone();
            verify.connect_clicked(move |_| submit_click());
            entry.connect_activate(move |_| submit());
        }
        (Some(row), Some(entry))
    } else {
        (None, None)
    };

    let feedback_lbl = Label::new(Some(match kind {
        BackendKind::Telegram => "Estado: sin sesión de Telegram.",
        _ => "Estado: sin sesión de Signal.",
    }));
    feedback_lbl.add_css_class("chat-header-sub");
    feedback_lbl.set_halign(Align::Start);
    feedback_lbl.set_wrap(true);
    card.append(&feedback_lbl);

    if kind == BackendKind::Signal {
        let history = GtkBox::new(Orientation::Vertical, 6);
        history.add_css_class("sync-card");
        let h_title = Label::new(Some("📥 Historial anterior"));
        h_title.add_css_class("chat-header-title");
        h_title.set_halign(Align::Start);
        let h_text = Label::new(Some(
            "Signal no entrega los mensajes anteriores a la vinculación. Si usas Signal Desktop oficial, Silfo puede leer su base local en modo solo lectura e importar conversaciones, mensajes y adjuntos, sin duplicar lo ya importado. La importación no modifica Signal Desktop.",
        ));
        h_text.add_css_class("chat-header-sub");
        h_text.set_halign(Align::Start);
        h_text.set_wrap(true);
        let h_btn = Button::with_label("Importar desde Signal Desktop");
        h_btn.add_css_class("icon-btn");
        {
            let handles = handles.clone();
            h_btn.connect_clicked(move |_| {
                let _ = handles.signal.send(SignalCommand::ImportDesktop);
            });
        }
        history.append(&h_title);
        history.append(&h_text);
        history.append(&h_btn);
        card.append(&history);
    }

    // Acción principal: iniciar sesión o volver a los chats.
    {
        let accounts = Rc::clone(accounts);
        let handles = handles.clone();
        let app_stack = app_stack.clone();
        action_btn.connect_clicked(move |_| {
            if accounts.borrow().state(kind).is_connected() {
                if let Some(stack) = app_stack.upgrade() {
                    stack.set_visible_child_name("chats");
                }
                return;
            }
            accounts
                .borrow_mut()
                .set_state(kind, AccountState::LoggingIn);
            match kind {
                BackendKind::Telegram => {
                    let _ = handles.telegram.send(TelegramCommand::StartQrLogin);
                }
                BackendKind::Signal => {
                    let _ = handles.signal.send(SignalCommand::StartLink);
                }
                _ => {}
            }
            trigger_refresh();
        });
    }
    {
        let accounts = Rc::clone(accounts);
        let handles = handles.clone();
        let sessions = Rc::clone(sessions);
        let active_window_chat_id = Rc::clone(active_window_chat_id);
        let active_bubble_chat_id = Rc::clone(active_bubble_chat_id);
        let right_stack = right_stack.clone();
        logout_btn.connect_clicked(move |_| {
            accounts.borrow_mut().mark_logged_out(kind);
            match kind {
                BackendKind::Telegram => {
                    let _ = handles
                        .telegram
                        .send(TelegramCommand::Logout { restart_qr: false });
                }
                BackendKind::Signal => {
                    let _ = handles.signal.send(SignalCommand::Logout);
                }
                _ => {}
            }
            // Cerrar la sesión de un servicio borra solo sus chats de memoria.
            sessions
                .borrow_mut()
                .retain(|c| backends::kind_from_chat_id(&c.id) != Some(kind));
            if active_window_chat_id
                .borrow()
                .as_deref()
                .and_then(backends::kind_from_chat_id)
                == Some(kind)
            {
                *active_window_chat_id.borrow_mut() = None;
            }
            if active_bubble_chat_id
                .borrow()
                .as_deref()
                .and_then(backends::kind_from_chat_id)
                == Some(kind)
            {
                *active_bubble_chat_id.borrow_mut() = None;
            }
            if let Some(stack) = right_stack.upgrade() {
                stack.set_visible_child_name("home");
            }
            trigger_refresh();
        });
    }
    {
        let handles = handles.clone();
        btn_refresh.connect_clicked(move |_| match kind {
            BackendKind::Telegram => {
                let _ = handles.telegram.send(TelegramCommand::StartQrLogin);
            }
            BackendKind::Signal => {
                let _ = handles.signal.send(SignalCommand::StartLink);
            }
            _ => {}
        });
    }
    {
        let handles = handles.clone();
        btn_cancel.connect_clicked(move |_| match kind {
            BackendKind::Telegram => {
                let _ = handles.telegram.send(TelegramCommand::CancelQrLogin);
            }
            BackendKind::Signal => {
                let _ = handles.signal.send(SignalCommand::CancelLink);
            }
            _ => {}
        });
    }

    let panel = AuthPanel {
        status_badge,
        feedback_lbl,
        qr_frame,
        qr_image,
        qr_countdown_lbl,
        expires_at: Rc::new(RefCell::new(None)),
        pass_row,
        action_btn,
        logout_btn,
    };

    Some((card, panel))
}
