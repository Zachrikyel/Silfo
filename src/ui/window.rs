//! Utilidades compartidas por el Modo Ventana: filtros, lista y gestión de chats.

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Orientation, Popover, ScrolledWindow, Widget};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;

use crate::accounts::AccountStore;
use crate::backends::signal::SignalCommand;
use crate::backends::telegram::TelegramCommand;
use crate::backends::{BackendKind, capabilities, descriptor, kind_from_chat_id};
use crate::config::PersistedConfig;
use crate::model::{ChatCategory, ChatId, ChatSession, MediaKind, MessageId, MockMessage};
use crate::ui::trigger_refresh;
use crate::util::{
    compute_initials, escape_and_autolink_segment, is_renderable_image_file,
    pick_avatar_color_class, single_line_preview,
};

pub(crate) fn make_simple_mock_msg(
    id: MessageId,
    sender: &str,
    text: &str,
    time: &str,
    outgoing: bool,
    reply_to_id: Option<MessageId>,
    reply_to_preview: Option<String>,
) -> MockMessage {
    MockMessage {
        id,
        author_id: None,
        sender: sender.to_string(),
        text: text.to_string(),
        markup_text: escape_and_autolink_segment(text),
        preview_text: text.to_string(),
        time: time.to_string(),
        outgoing,
        edited: false,
        reply_to_id,
        reply_to_preview,
        image_path: None,
        media_kind: MediaKind::None,
        media_state: crate::model::MediaDownloadState::NotStarted,
        is_sticker: false,
        grouped_id: None,
        views: None,
        reactions: Vec::new(),
        my_reaction: None,
        ttl_seconds: None,
        media_size: None,
        media_name: None,
        ephemeral_consumed: false,
    }
}

/// Sin datos de demostración: la lista arranca vacía y solo se llena con los
/// motores reales. Las conversaciones falsas se mezclaban con los chats de
/// Signal y Telegram y parecían mensajes reales sin serlo.
pub(crate) fn initial_sessions() -> Vec<ChatSession> {
    Vec::new()
}

pub(crate) fn scroll_to_bottom_later(scroll: &ScrolledWindow) {
    // El layout de una lista larga termina después del primer tick; se reintenta
    // una vez para que el panel flotante no se quede a medio historial.
    for delay in [45u64, 280] {
        let scroll_clone = scroll.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let adj = scroll_clone.vadjustment();
            let target = (adj.upper() - adj.page_size()).max(0.0);
            adj.set_value(target);
        });
    }
}

pub(crate) fn scroll_to_unread_or_bottom_later(
    scroll: &ScrolledWindow,
    messages_box: &GtkBox,
    unread_anchor: Option<Widget>,
) {
    for delay in [55u64, 280] {
        let scroll_clone = scroll.clone();
        let box_clone = messages_box.clone();
        let anchor = unread_anchor.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let adj = scroll_clone.vadjustment();
            if let Some(anchor) = &anchor
                && let Some(bounds) = anchor.compute_bounds(&box_clone)
            {
                let max_val = (adj.upper() - adj.page_size()).max(0.0);
                let desired = ((bounds.y() as f64) - 75.0).clamp(0.0, max_val);
                adj.set_value(desired);
                return;
            }
            let target = (adj.upper() - adj.page_size()).max(0.0);
            adj.set_value(target);
        });
    }
}

/// Desplaza el historial hasta el widget real de un mensaje ya renderizado.
///
/// Se reintenta tras el primer tick porque las imágenes cambian la altura de la
/// fila después de cargarse; calcular una sola vez dejaría el mensaje fuera de
/// posición. No usa porcentajes: si el widget no existe, no mueve el scroll.
pub(crate) fn scroll_to_message_later(
    scroll: &ScrolledWindow,
    messages_box: &GtkBox,
    message_id: &MessageId,
) {
    for delay in [60u64, 320] {
        let scroll_clone = scroll.clone();
        let box_clone = messages_box.clone();
        let id = message_id.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let Some(widget) = crate::ui::messages::widget_for_message(&box_clone, &id) else {
                return;
            };
            let Some(bounds) = widget.compute_bounds(&box_clone) else {
                return;
            };
            let adj = scroll_clone.vadjustment();
            let max = (adj.upper() - adj.page_size()).max(0.0);
            let target =
                (adj.value() + f64::from(bounds.y()) - adj.page_size() / 3.0).clamp(0.0, max);
            adj.set_value(target);
        });
    }
}

/// Filtros permitidos en la primera columna: «Todo» y solo servicios con sesión.
pub(crate) fn allowed_service_filters(
    accounts: &AccountStore,
) -> Vec<(&'static str, Option<BackendKind>)> {
    let mut filters = vec![("ALL", None)];
    filters.extend(
        accounts
            .active_or_remembered_kinds()
            .into_iter()
            .map(|kind| (descriptor(kind).name, Some(kind))),
    );
    filters
}

/// Si el servicio activo dejó de tener sesión, vuelve a «Todo».
pub(crate) fn normalize_service_filter(accounts: &AccountStore, filter: &Rc<RefCell<String>>) {
    let allowed = allowed_service_filters(accounts);
    let current = filter.borrow();
    if !allowed.iter().any(|(key, _)| *key == current.as_str()) {
        drop(current);
        *filter.borrow_mut() = "ALL".to_string();
    }
}

/// Al cambiar de pestaña, la Columna 3 no debe quedarse mostrando un chat ajeno.
/// Conserva la selección si pertenece a la pestaña; si no, elige el primero visible
/// o limpia la conversación.
pub(crate) fn resolve_tab_selection(
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    active_window_chat_id: &Rc<RefCell<Option<ChatId>>>,
    right_stack: &gtk4::Stack,
    tab: crate::model::CenterTab,
    service_filter: &str,
    query: &str,
) {
    // La selección debe usar exactamente el mismo predicado que pinta la lista:
    // servicio + pestaña + búsqueda. Si no, se abría un chat que no estaba visible.
    let is_visible = |chat: &ChatSession| {
        if service_filter != "ALL" && chat.service_name != service_filter {
            return false;
        }
        if query.is_empty() {
            chat.matches_tab(tab)
        } else {
            chat.contact_name.to_lowercase().contains(query)
                || chat
                    .messages
                    .iter()
                    .any(|m| m.preview_text.to_lowercase().contains(query))
        }
    };

    let current = active_window_chat_id.borrow().clone();
    let list = sessions.borrow();
    let still_valid = current
        .as_ref()
        .and_then(|cid| list.iter().find(|chat| &chat.id == cid))
        .is_some_and(is_visible);
    if still_valid {
        return;
    }
    let next = list
        .iter()
        .find(|chat| is_visible(chat))
        .map(|chat| chat.id.clone());
    drop(list);
    *active_window_chat_id.borrow_mut() = next;
    right_stack.set_visible_child_name(if active_window_chat_id.borrow().is_some() {
        "chat"
    } else {
        "home"
    });
}

/// Fijado que debe mostrar la barra: respeta el índice de recorrido cuando hay
/// varios y recurre al id/preview heredados cuando la colección está vacía.
pub(crate) fn current_pinned(
    chat: &ChatSession,
    cycle: &HashMap<ChatId, usize>,
) -> Option<(MessageId, String)> {
    if !chat.pinned_messages.is_empty() {
        let index = *cycle.get(&chat.id).unwrap_or(&0) % chat.pinned_messages.len();
        return chat.pinned_messages.get(index).cloned();
    }
    chat.pinned_msg_id.clone().map(|id| {
        let preview = chat
            .messages
            .iter()
            .find(|message| message.id == id)
            .map(|message| single_line_preview(&message.preview_text))
            .filter(|preview| !preview.is_empty())
            .or_else(|| chat.pinned_preview.clone())
            .unwrap_or_else(|| "Mensaje fijado".to_string());
        (id, preview)
    })
}

/// Inserta o actualiza un mensaje entrante en la lista de chats. Telegram y Signal
/// comparten esta lógica: eco del mensaje local, contador de no leídos, divisor y
/// descarte de burbujas ocultas. Devuelve `(repintar, bajar al final)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_incoming_message(
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    pending_sends: &Rc<RefCell<HashMap<ChatId, VecDeque<String>>>>,
    active_window_chat_id: &Rc<RefCell<Option<ChatId>>>,
    active_bubble_chat_id: &Rc<RefCell<Option<ChatId>>>,
    at_bottom: &Rc<RefCell<bool>>,
    tg_cmd_tx: Option<&tokio_mpsc::UnboundedSender<TelegramCommand>>,
    sg_cmd_tx: Option<&tokio_mpsc::UnboundedSender<SignalCommand>>,
    chat_id: ChatId,
    contact_name: String,
    mut message: MockMessage,
    service_name: &str,
    service_badge: &str,
    service_css_class: &str,
    history_loaded: bool,
) -> (bool, bool) {
    let msg_id = message.id.clone();
    let outgoing = message.outgoing;
    let is_active_win = active_window_chat_id.borrow().as_deref() == Some(chat_id.as_str());
    let is_active_bub = active_bubble_chat_id.borrow().as_deref() == Some(chat_id.as_str());

    let mut list = sessions.borrow_mut();
    if let Some(pos) = list.iter().position(|c| c.id == chat_id) {
        let mut chat = list.remove(pos);

        if message.reply_to_preview.is_none()
            && let Some(rid) = message.reply_to_id.clone()
        {
            message.reply_to_preview = chat
                .messages
                .iter()
                .find(|m| m.id == rid)
                .map(|m| format!("{}: {}", m.sender, single_line_preview(&m.preview_text)));
        }

        if let Some(existing) = chat
            .messages
            .iter_mut()
            .find(|m| m.id == msg_id && !msg_id.is_zero())
        {
            existing.text = message.text;
            existing.markup_text = message.markup_text;
            existing.preview_text = message.preview_text;
            existing.edited = message.edited;
            existing.is_sticker = message.is_sticker;
            existing.views = message.views;
            existing.reactions = message.reactions;
            existing.my_reaction = message.my_reaction;
            existing.ttl_seconds = message.ttl_seconds;
            existing.media_size = message.media_size;
            existing.media_name = message.media_name;
            existing.media_state = message.media_state;
            if message.image_path.is_some() {
                existing.image_path = message.image_path;
            }
        } else {
            let is_local_echo = if outgoing {
                let mut pending = pending_sends.borrow_mut();
                let queue = pending.entry(chat_id.clone()).or_default();
                let matched = queue.front() == Some(&message.text);
                if matched {
                    queue.pop_front();
                }
                matched
            } else {
                false
            };
            if is_local_echo {
                if let Some(last_m) = chat.messages.last_mut() {
                    last_m.id = msg_id.clone();
                    last_m.time = message.time;
                    last_m.markup_text = message.markup_text;
                }
                if !chat.forced_unread {
                    chat.unread_count = 0;
                    chat.read_inbox_max_id = chat.read_inbox_max_id.max(msg_id.as_i64());
                    chat.unread_divider_max_id = None;
                }
            } else {
                chat.messages.push(message);
                if outgoing {
                    if !chat.forced_unread {
                        chat.unread_count = 0;
                        chat.read_inbox_max_id = chat.read_inbox_max_id.max(msg_id.as_i64());
                        chat.unread_divider_max_id = None;
                    }
                } else if (is_active_win || is_active_bub) && *at_bottom.borrow() {
                    chat.forced_unread = false;
                    chat.unread_count = 0;
                    chat.read_inbox_max_id = chat.read_inbox_max_id.max(msg_id.as_i64());
                    if chat_id.starts_with("tg_")
                        && let Some(tx) = tg_cmd_tx
                    {
                        let _ = tx.send(TelegramCommand::MarkAsRead {
                            chat_id: chat_id.clone(),
                        });
                    }
                    if chat_id.starts_with("sg_")
                        && let Some(tx) = sg_cmd_tx
                    {
                        let _ = tx.send(SignalCommand::MarkRead {
                            chat_id: chat_id.clone(),
                        });
                    }
                } else {
                    if chat.unread_count == 0 && chat.read_inbox_max_id > 0 {
                        chat.unread_divider_max_id = Some(chat.read_inbox_max_id);
                    }
                    chat.unread_count += 1;
                }
                if !outgoing && !chat.is_muted_or_archived() {
                    chat.dismissed = false;
                }
            }
        }
        list.insert(0, chat);
    } else {
        let avatar_file = PersistedConfig::avatars_dir().join(format!("{}.jpg", chat_id));
        list.insert(
            0,
            ChatSession {
                id: chat_id.clone(),
                contact_name: contact_name.clone(),
                initials: compute_initials(&contact_name),
                service_name: service_name.to_string(),
                service_badge: service_badge.to_string(),
                service_css_class: service_css_class.to_string(),
                avatar_color_class: pick_avatar_color_class(&chat_id),
                avatar_path: is_renderable_image_file(&avatar_file).then_some(avatar_file),
                unread_count: if outgoing { 0 } else { 1 },
                pinned: false,
                pinned_msg_id: None,
                pinned_preview: None,
                pinned_messages: Vec::new(),
                read_inbox_max_id: if outgoing { msg_id.as_i64() } else { 0 },
                read_outbox_max_id: 0,
                unread_divider_max_id: None,
                forced_unread: false,
                dismissed: false,
                history_loaded,
                category: ChatCategory::Direct,
                archived: false,
                muted: false,
                mute_until: None,
                folder_id: None,
                presence: None,
                messages: vec![message],
            },
        );
    }
    drop(list);
    (true, is_active_win || is_active_bub)
}

/// Construye el Popover de gestión de chat (Archivar / Desarchivar, Marcar como no leído, Vaciar historial, Eliminar chat)
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_chat_management_popover(
    chat_id: &str,
    is_archived: bool,
    is_muted: bool,
    has_unread: bool,
    is_pinned: bool,
    sessions: &Rc<RefCell<Vec<ChatSession>>>,
    active_window_chat_id: &Rc<RefCell<Option<ChatId>>>,
    active_bubble_chat_id: &Rc<RefCell<Option<ChatId>>>,
    tg_cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    sg_cmd_tx: &tokio_mpsc::UnboundedSender<SignalCommand>,
) -> Popover {
    let pop = Popover::new();
    pop.add_css_class("tg-context-popover");
    pop.set_has_arrow(true);
    let caps = kind_from_chat_id(chat_id)
        .map(capabilities)
        .unwrap_or_else(|| capabilities(BackendKind::Telegram));

    let vbox = GtkBox::new(Orientation::Vertical, 4);

    // 0. Fijar / Desfijar (orden local, persistente)
    let pin_label = if is_pinned {
        "📌 Desfijar chat"
    } else {
        "📌 Fijar chat arriba"
    };
    let btn_pin = Button::with_label(pin_label);
    btn_pin.add_css_class("popover-menu-btn");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_pin.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            let next = !is_pinned;
            if let Some(c) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid) {
                c.pinned = next;
            }
            if cid.starts_with("tg_") {
                let _ = tg_tx.send(TelegramCommand::PinChat {
                    chat_id: cid.clone(),
                    pinned: next,
                });
            } else if cid.starts_with("sg_") {
                let _ = sg_tx.send(SignalCommand::PinChat {
                    chat_id: cid.clone(),
                    pinned: next,
                });
            }
            trigger_refresh();
        });
    }
    vbox.append(&btn_pin);

    // 0b. Silenciar / activar notificaciones (servidor). Es independiente de archivar.
    let mute_label = if is_muted {
        "🔔 Activar notificaciones"
    } else {
        "🔕 Silenciar chat"
    };
    let btn_mute = Button::with_label(mute_label);
    btn_mute.add_css_class("popover-menu-btn");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let tg_tx = tg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_mute.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            let next_muted = !is_muted;
            if let Some(c) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid) {
                c.muted = next_muted;
                if !next_muted {
                    c.mute_until = None;
                }
            }
            if cid.starts_with("tg_") {
                let _ = tg_tx.send(TelegramCommand::SetMuted {
                    chat_id: cid.clone(),
                    muted: next_muted,
                });
            }
            trigger_refresh();
        });
    }
    vbox.append(&btn_mute);

    // 1. Archivar / Desarchivar
    let arch_label = if is_archived {
        "📤 Sacar de archivados"
    } else {
        "📥 Archivar chat"
    };
    let btn_arch = Button::with_label(arch_label);
    btn_arch.add_css_class("popover-menu-btn");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let tg_tx = tg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_arch.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            let next_arch = !is_archived;
            if let Some(c) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid) {
                c.archived = next_arch;
            }
            if cid.starts_with("tg_") {
                let _ = tg_tx.send(TelegramCommand::ArchiveChat {
                    chat_id: cid.clone(),
                    archived: next_arch,
                });
            }
            trigger_refresh();
        });
    }
    vbox.append(&btn_arch);

    // 2. Marcar como no leído / leído
    let unread_label = if has_unread {
        "✓✓ Marcar como leído"
    } else {
        "🔵 Marcar como no leído"
    };
    let btn_unread = Button::with_label(unread_label);
    btn_unread.add_css_class("popover-menu-btn");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let tg_tx = tg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_unread.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            if let Some(c) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid) {
                if has_unread {
                    c.forced_unread = false;
                    c.unread_count = 0;
                    c.unread_divider_max_id = None;
                } else {
                    c.forced_unread = true;
                    c.unread_count = 1;
                    if c.unread_divider_max_id.is_none() && c.read_inbox_max_id > 0 {
                        c.unread_divider_max_id = Some(c.read_inbox_max_id);
                    }
                }
            }
            if cid.starts_with("tg_") {
                if has_unread {
                    let _ = tg_tx.send(TelegramCommand::MarkAsRead {
                        chat_id: cid.clone(),
                    });
                } else {
                    let _ = tg_tx.send(TelegramCommand::MarkAsUnread {
                        chat_id: cid.clone(),
                    });
                }
            }
            trigger_refresh();
        });
    }
    vbox.append(&btn_unread);

    // 3. Vaciar historial del chat
    let btn_clear = Button::with_label("🧹 Vaciar historial de mensajes");
    btn_clear.add_css_class("popover-menu-btn");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let tg_tx = tg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_clear.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            // No se borra nada localmente hasta que el servicio confirme; si falla,
            // el chat conserva su historial y el error se muestra en el panel.
            let _ = &sessions_ref;
            if cid.starts_with("tg_") {
                let _ = tg_tx.send(TelegramCommand::ClearOrDeleteChat {
                    chat_id: cid.clone(),
                    just_clear: true,
                });
            } else if let Some(c) = sessions_ref.borrow_mut().iter_mut().find(|c| c.id == cid) {
                // Signal todavía no expone vaciado remoto: se limpia solo lo local
                // y la acción permanece oculta para ese servicio en el menú.
                c.messages.clear();
                c.forced_unread = false;
                c.unread_count = 0;
                c.unread_divider_max_id = None;
                trigger_refresh();
            }
            trigger_refresh();
        });
    }
    // Solo aparece si el motor puede vaciar el historial completo de verdad.
    btn_clear.set_visible(caps.clear_history);
    vbox.append(&btn_clear);

    // 4. Eliminar chat / Salir
    let btn_del = Button::with_label("🗑 Eliminar chat");
    btn_del.add_css_class("popover-menu-btn");
    btn_del.add_css_class("popover-menu-danger");
    {
        let cid = ChatId::new(chat_id);
        let sessions_ref = Rc::clone(sessions);
        let win_chat_ref = Rc::clone(active_window_chat_id);
        let bub_chat_ref = Rc::clone(active_bubble_chat_id);
        let tg_tx = tg_cmd_tx.clone();
        let pop_ref = pop.downgrade();
        btn_del.connect_clicked(move |_| {
            if let Some(pop) = pop_ref.upgrade() {
                pop.popdown();
            }
            if cid.starts_with("tg_") {
                // Telegram confirma con `ChatDeleted`; borrar antes dejaría la UI
                // sin chat aunque el servidor hubiera rechazado la operación.
                let _ = tg_tx.send(TelegramCommand::ClearOrDeleteChat {
                    chat_id: cid.clone(),
                    just_clear: false,
                });
            } else {
                let mut list = sessions_ref.borrow_mut();
                list.retain(|c| c.id != cid);
                if win_chat_ref.borrow().as_deref() == Some(cid.as_str()) {
                    *win_chat_ref.borrow_mut() = list.first().map(|c| c.id.clone());
                }
                if bub_chat_ref.borrow().as_deref() == Some(cid.as_str()) {
                    *bub_chat_ref.borrow_mut() = None;
                }
            }
            trigger_refresh();
        });
    }
    vbox.append(&btn_del);
    btn_del.set_sensitive(caps.delete_chats);
    if !caps.delete_chats {
        btn_del.set_tooltip_text(Some("Este servicio no permite eliminar chats"));
    }

    pop.set_child(Some(&vbox));
    pop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::AccountState;

    #[test]
    fn filtros_incluyen_solo_servicios_con_sesion() {
        let mut store = AccountStore::default();
        store.set_state(BackendKind::Telegram, AccountState::Connected);
        store.set_state(BackendKind::Signal, AccountState::AwaitingQr);

        let filters = allowed_service_filters(&store);

        assert_eq!(
            filters,
            vec![("ALL", None), ("Telegram", Some(BackendKind::Telegram))]
        );
    }

    #[test]
    fn un_servicio_recordado_sigue_visible_si_esta_reconectando() {
        let mut store = AccountStore::default();
        store.set_state(BackendKind::Signal, AccountState::Error);
        store.set_remembered_in_memory(BackendKind::Signal, true);

        let filters = allowed_service_filters(&store);

        assert_eq!(
            filters,
            vec![("ALL", None), ("Signal", Some(BackendKind::Signal))]
        );
    }

    #[test]
    fn filtro_activo_invalido_vuelve_a_todo() {
        let mut store = AccountStore::default();
        store.set_state(BackendKind::Telegram, AccountState::Connected);
        let filter = Rc::new(RefCell::new("Signal".to_string()));

        normalize_service_filter(&store, &filter);

        assert_eq!(*filter.borrow(), "ALL");
    }

    #[test]
    fn el_fijado_actual_recorre_la_coleccion_y_usa_el_respaldo() {
        let mut chat = crate::ui::demo::sessions().remove(0);
        let mut cycle = HashMap::new();

        chat.pinned_messages = vec![
            (MessageId::from(1), "primero".to_string()),
            (MessageId::from(2), "segundo".to_string()),
        ];
        cycle.insert(chat.id.clone(), 1);
        assert_eq!(
            current_pinned(&chat, &cycle).map(|(_, preview)| preview),
            Some("segundo".to_string())
        );

        chat.pinned_messages.clear();
        chat.pinned_msg_id = Some(MessageId::from(999));
        chat.pinned_preview = Some("herencia".to_string());
        assert_eq!(
            current_pinned(&chat, &cycle).map(|(_, preview)| preview),
            Some("herencia".to_string())
        );
    }
}
