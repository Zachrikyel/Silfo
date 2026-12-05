//! Interfaz de Silfo: Modo Ventana y Modo Burbujas sobre GTK4.
//!
//! Este módulo orquesta el estado compartido y el bucle de eventos de los motores.
//! Las piezas autocontenidas viven en submódulos: estilos, autenticación, mensajes,
//! utilidades del Modo Ventana y del Modo Burbuja.

pub(crate) mod auth;
pub(crate) mod bubbles;
pub(crate) mod composer;
pub(crate) mod demo;
pub(crate) mod messages;
pub(crate) mod style;
pub(crate) mod window;

use crate::accounts::{AccountState, AccountStore};
use crate::backends;
use crate::backends::Backend;
use crate::backends::signal::{SignalBackend, SignalCommand, SignalEvent};
use crate::backends::telegram::TelegramBackend;
use crate::backends::telegram::{TelegramCommand, TelegramEvent};
use crate::backends::{BACKENDS, BackendKind, BackendStatus};
use crate::config::{
    DEFAULT_PANEL_H, DEFAULT_PANEL_W, MAX_CONTACTS_COL_W, MAX_PANEL_H, MAX_PANEL_W,
    MIN_CONTACTS_COL_W, MIN_PANEL_H, MIN_PANEL_W, PersistedConfig,
};
use crate::model::{
    CenterTab, ChatCategory, ChatId, ChatSession, ComposeAction, ExpandDirection,
    MediaDownloadState, MediaKind, MessageExpiration, MessageId, MockMessage,
};
use crate::util::{
    escape_and_autolink_segment, format_presence, short_list_time, single_line_preview,
};

use crate::icons::{brand_icon_image, silfo_symbol_image};
use crate::media_pipeline::{clear_cache_dir, dir_usage, human_size};
use gtk4::gdk;
use gtk4::glib;
use gtk4::pango::EllipsizeMode;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, Entry, EventControllerMotion,
    GestureClick, GestureDrag, Justification, Label, MenuButton, Orientation, Overflow, Overlay,
    Paned, PolicyType, PropagationPhase, ScrolledWindow, Stack, StackTransitionType, Widget,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;

use self::auth::*;
use self::bubbles::{ResizeEdge, make_recalculate_layout};
use self::composer::build_composer;
use self::messages::*;
use self::style::*;
use self::window::*;

thread_local! {
    /// Reconstrucción completa de la interfaz. Vive en el hilo GTK y es la única
    /// referencia fuerte a los contenedores permanentes.
    ///
    /// Los manejadores de señales llaman a `trigger_refresh()` en lugar de capturar
    /// este `Rc`: así una fila o un botón recién creado no puede mantener vivo a su
    /// propio contenedor (ciclo contenedor → hijo → closure → contenedor).
    static REFRESH_UI: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Vuelve a pintar la interfaz desde cualquier señal sin capturar widgets ancestros.
pub(crate) fn trigger_refresh() {
    // Se clona el `Rc` antes de invocarlo para no mantener el `RefCell` prestado
    // durante la reconstrucción (que puede volver a entrar en otras señales).
    let callback = REFRESH_UI.with(|slot| slot.borrow().clone());
    if let Some(callback) = callback {
        callback();
    }
}

/// Canales de comando de los motores implementados. La UI los usa para despachar
/// una acción del Inicio al backend correcto sin conocer sus detalles internos.
#[derive(Clone)]
pub(crate) struct BackendHandles {
    pub(crate) telegram: tokio_mpsc::UnboundedSender<TelegramCommand>,
    pub(crate) signal: tokio_mpsc::UnboundedSender<SignalCommand>,
}

/// Tamaño máximo utilizable del monitor que contiene `(x, y)` (o el primero).
///
/// La configuración puede venir de una pantalla más grande (por ejemplo,
/// `win_size=1458,680` en un portátil de 1366 px). Restaurarla tal cual deja la
/// tercera columna fuera de la pantalla; se limita antes de presentar la ventana.
fn monitor_work_area(x: i32, y: i32) -> Option<(i32, i32)> {
    let display = gdk::Display::default()?;
    let monitors = display.monitors();
    let mut chosen = None;
    for index in 0..monitors.n_items() {
        let Some(monitor) = monitors
            .item(index)
            .and_then(|item| item.downcast::<gdk::Monitor>().ok())
        else {
            continue;
        };
        let geometry = monitor.geometry();
        if geometry.x() <= x
            && x < geometry.x() + geometry.width()
            && geometry.y() <= y
            && y < geometry.y() + geometry.height()
        {
            chosen = Some((geometry.width(), geometry.height()));
            break;
        }
    }
    if chosen.is_none()
        && let Some(monitor) = monitors
            .item(0)
            .and_then(|item| item.downcast::<gdk::Monitor>().ok())
    {
        let geometry = monitor.geometry();
        chosen = Some((geometry.width(), geometry.height()));
    }
    chosen
}

/// Límites reales de la ventana: deja margen para decoración/paneles y nunca
/// baja del mínimo funcional. Devuelve el tamaño que se puede guardar.
fn clamp_window_size(width: i32, height: i32, x: i32, y: i32) -> (i32, i32) {
    let Some((screen_w, screen_h)) = monitor_work_area(x, y) else {
        return (width.clamp(760, 1920), height.clamp(480, 1080));
    };
    (
        width.clamp(760, (screen_w - 24).max(760)),
        height.clamp(480, (screen_h - 48).max(480)),
    )
}

/// Resultado de la búsqueda remota del chat abierto. La lista local sigue
/// mostrándose al instante; esta se fusiona cuando el backend responde.
#[derive(Default, Clone)]
struct RemoteSearchState {
    chat_id: Option<ChatId>,
    query: String,
    generation: u64,
    loading: bool,
    error: Option<String>,
    results: Vec<MockMessage>,
}

pub(crate) fn build_ui(app: &Application) {
    let config = Rc::new(RefCell::new(PersistedConfig::load()));
    let accounts = Rc::new(RefCell::new(AccountStore::load()));
    let mock_mode = std::env::var_os("SILFO_MOCK").is_some();
    let start_in_chats = accounts.borrow().any_remembered() || mock_mode;
    let sessions = Rc::new(RefCell::new(if mock_mode {
        demo::sessions()
    } else {
        initial_sessions()
    }));
    // Textos enviados pero aún no confirmados por Telegram, por chat, en orden de envío.
    // Permite emparejar el eco local con el mensaje remoto aunque se repita el mismo texto.
    let pending_sends: Rc<RefCell<HashMap<ChatId, VecDeque<String>>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let (tg_event_tx, tg_event_rx) = std_mpsc::channel::<TelegramEvent>();
    let tg_cmd_tx = TelegramBackend.spawn(tg_event_tx);
    let (sg_event_tx, sg_event_rx) = std_mpsc::channel::<SignalEvent>();
    let sg_cmd_tx = SignalBackend.spawn(sg_event_tx);
    let handles = BackendHandles {
        telegram: tg_cmd_tx.clone(),
        signal: sg_cmd_tx.clone(),
    };

    let expanded = Rc::new(RefCell::new(false));
    let active_bubble_chat_id: Rc<RefCell<Option<ChatId>>> = Rc::new(RefCell::new(None));
    // Ningún chat preseleccionado: la lista llega de los motores reales y
    // `DialogsLoaded`/`ChatsLoaded` eligen el primero disponible.
    let active_window_chat_id: Rc<RefCell<Option<ChatId>>> = Rc::new(RefCell::new(None));
    if mock_mode {
        // `SILFO_MOCK_CHAT=<id>` permite abrir directamente un chat de prueba
        // (por ejemplo, el que muestra estados de descarga) sin navegar.
        let preferred = std::env::var("SILFO_MOCK_CHAT").ok();
        let sessions_ref = sessions.borrow();
        *active_window_chat_id.borrow_mut() = sessions_ref
            .iter()
            .find(|chat| preferred.as_deref() == Some(chat.id.as_str()))
            .or_else(|| sessions_ref.first())
            .map(|chat| chat.id.clone());
    }
    // La primera columna cumple el requisito «Todo» + servicios conectados.
    let active_service_filter: Rc<RefCell<String>> = Rc::new(RefCell::new("ALL".to_string()));
    let active_center_tab: Rc<RefCell<CenterTab>> = Rc::new(RefCell::new(CenterTab::Direct));
    let search_query: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let window_chat_search: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    // Índice del fijado que muestra la barra cuando el chat tiene varios.
    let pinned_cycle: Rc<RefCell<HashMap<ChatId, usize>>> = Rc::new(RefCell::new(HashMap::new()));
    // Búsqueda remota (histórico completo) y contador de generación para
    // descartar respuestas de consultas antiguas.
    let remote_search: Rc<RefCell<RemoteSearchState>> =
        Rc::new(RefCell::new(RemoteSearchState::default()));
    let search_generation = Rc::new(std::cell::Cell::new(0u64));
    // Chat cuyo historial se sustituyó por una ventana de contexto (navegación
    // a fijados/búsqueda) y el mensaje al que hay que desplazarse.
    let history_context: Rc<RefCell<Option<ChatId>>> = Rc::new(RefCell::new(None));
    let pending_navigation: Rc<RefCell<Option<MessageId>>> = Rc::new(RefCell::new(None));
    let tg_connected = Rc::new(RefCell::new(false));
    let is_resizing_panel = Rc::new(RefCell::new(false));
    let is_rebuilding_ui = Rc::new(RefCell::new(false));

    let win_unread_anchor: Rc<RefCell<Option<Widget>>> = Rc::new(RefCell::new(None));
    let bubble_unread_anchor: Rc<RefCell<Option<Widget>>> = Rc::new(RefCell::new(None));
    // Indica si el usuario está cerca del final de alguno de los dos chats visibles.
    // Evita marcar como leídos mensajes nuevos mientras se lee historial antiguo.
    let at_bottom: Rc<RefCell<bool>> = Rc::new(RefCell::new(true));

    // Estado de Responder / Editar mensaje tanto en Modo Ventana como en Modo Burbuja
    // Cada modo tiene su propio estado de respuesta/edición: no deben compartirlo.
    let window_compose_action: Rc<RefCell<Option<ComposeAction>>> = Rc::new(RefCell::new(None));
    let bubble_compose_action: Rc<RefCell<Option<ComposeAction>>> = Rc::new(RefCell::new(None));

    // ========================================================================
    // 1. SUPERFICIE FLOTANTE DE BURBUJAS (MODO BURBUJA - FASE 1)
    // ========================================================================
    let bubble_window = ApplicationWindow::builder()
        .application(app)
        .title("Silfo · Flotante")
        .default_width(1)
        .default_height(1)
        .decorated(false)
        .resizable(false)
        .build();
    bubble_window.add_css_class("bubble-surface");

    bubble_window.init_layer_shell();
    bubble_window.set_namespace(Some("silfo-chat-dock"));
    bubble_window.set_layer(if config.borrow().use_overlay_layer {
        Layer::Overlay
    } else {
        Layer::Top
    });
    bubble_window.set_anchor(Edge::Top, true);
    bubble_window.set_anchor(Edge::Left, true);
    bubble_window.set_anchor(Edge::Right, false);
    bubble_window.set_anchor(Edge::Bottom, false);
    bubble_window.set_exclusive_zone(-1);
    bubble_window.set_keyboard_mode(KeyboardMode::None);
    bubble_window.set_margin(Edge::Left, config.borrow().x);
    bubble_window.set_margin(Edge::Top, config.borrow().y);

    let root_box = GtkBox::new(
        config.borrow().direction.panel_container_orientation(),
        ROOT_SPACING,
    );
    root_box.set_valign(Align::Start);
    root_box.set_halign(Align::Start);

    let dock_box = GtkBox::new(config.borrow().direction.strip_orientation(), DOCK_SPACING);
    dock_box.set_valign(Align::Start);
    dock_box.set_halign(Align::Start);

    let master_overlay = Overlay::new();
    master_overlay.set_halign(Align::Start);
    master_overlay.set_valign(Align::Start);

    let master_btn = Button::new();
    master_btn.add_css_class("master-bubble");
    master_btn.set_size_request(MASTER_SIZE, MASTER_SIZE);
    master_btn.set_tooltip_text(Some(
        "Silfo: Clic para desplegar chats privados · Arrastrar (cerrada) para mover",
    ));
    if let Some(master_icon) = silfo_icon_image(MASTER_SIZE) {
        master_btn.set_child(Some(&master_icon));
    }
    master_overlay.set_child(Some(&master_btn));

    let master_badge = Label::new(Some("0"));
    master_badge.add_css_class("badge-unread");
    master_badge.set_halign(Align::End);
    master_badge.set_valign(Align::Start);
    master_overlay.add_overlay(&master_badge);

    let strip_box = GtkBox::new(config.borrow().direction.strip_orientation(), STRIP_SPACING);
    strip_box.set_visible(false);
    strip_box.set_valign(Align::Start);
    strip_box.set_halign(Align::Start);

    dock_box.append(&master_overlay);
    dock_box.append(&strip_box);

    // Panel flotante de chat individual (Modo Burbuja)
    let chat_panel = GtkBox::new(Orientation::Vertical, 8);
    chat_panel.add_css_class("chat-panel");
    chat_panel.set_size_request(config.borrow().panel_w, config.borrow().panel_h);
    chat_panel.set_visible(false);
    chat_panel.set_valign(Align::Start);
    chat_panel.set_halign(Align::Start);

    let bubble_header_box = GtkBox::new(Orientation::Horizontal, 6);
    bubble_header_box.set_valign(Align::Center);

    let bubble_title_box = GtkBox::new(Orientation::Vertical, 2);
    bubble_title_box.set_hexpand(true);
    bubble_title_box.set_valign(Align::Center);

    let bubble_header_title = Label::new(Some("Selecciona un chat"));
    bubble_header_title.add_css_class("chat-header-title");
    bubble_header_title.set_halign(Align::Start);
    bubble_header_title.set_ellipsize(EllipsizeMode::End);
    bubble_header_title.set_max_width_chars(22);

    let bubble_header_sub = Label::new(Some("Modo Burbuja · Arrastra bordes para ampliar"));
    bubble_header_sub.add_css_class("chat-header-sub");
    bubble_header_sub.set_halign(Align::Start);
    bubble_header_sub.set_ellipsize(EllipsizeMode::End);

    bubble_title_box.append(&bubble_header_title);
    bubble_title_box.append(&bubble_header_sub);

    let btn_bubble_to_window = Button::with_label("🗖");
    btn_bubble_to_window.add_css_class("icon-btn");
    btn_bubble_to_window.set_valign(Align::Center);
    btn_bubble_to_window.set_tooltip_text(Some("Abrir este chat en Modo Ventana"));

    let btn_collapse_panel = Button::with_label("—");
    btn_collapse_panel.add_css_class("icon-btn");
    btn_collapse_panel.set_valign(Align::Center);
    btn_collapse_panel.set_tooltip_text(Some("Minimizar conversación a la burbuja"));

    let btn_dismiss_bubble = Button::with_label("×");
    btn_dismiss_bubble.add_css_class("icon-btn");
    btn_dismiss_bubble.set_valign(Align::Center);
    btn_dismiss_bubble.set_tooltip_text(Some("Ocultar burbuja hasta nuevo mensaje"));

    bubble_header_box.append(&bubble_title_box);
    bubble_header_box.append(&btn_bubble_to_window);
    bubble_header_box.append(&btn_collapse_panel);
    bubble_header_box.append(&btn_dismiss_bubble);

    let bubble_pinned_bar = GtkBox::new(Orientation::Horizontal, 6);
    bubble_pinned_bar.add_css_class("pinned-message-bar");
    bubble_pinned_bar.set_visible(false);
    let bubble_pinned_lbl = Label::new(None);
    bubble_pinned_lbl.add_css_class("pinned-message-preview");
    bubble_pinned_lbl.set_halign(Align::Start);
    bubble_pinned_lbl.set_single_line_mode(true);
    bubble_pinned_lbl.set_width_chars(1);
    bubble_pinned_lbl.set_ellipsize(EllipsizeMode::End);
    bubble_pinned_bar.append(&bubble_pinned_lbl);

    let bubble_messages_box = GtkBox::new(Orientation::Vertical, 8);
    bubble_messages_box.set_vexpand(true);

    let bubble_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_width(false)
        .vexpand(true)
        .child(&bubble_messages_box)
        .build();

    let bubble_scroll_overlay = Overlay::new();
    bubble_scroll_overlay.set_vexpand(true);
    bubble_scroll_overlay.set_child(Some(&bubble_scroll));

    let btn_bubble_jump_bottom = Button::with_label("↓");
    btn_bubble_jump_bottom.add_css_class("scroll-bottom-btn");
    btn_bubble_jump_bottom.set_halign(Align::End);
    btn_bubble_jump_bottom.set_valign(Align::End);
    btn_bubble_jump_bottom.set_visible(false);
    btn_bubble_jump_bottom.set_tooltip_text(Some("Ir al final del chat y marcar como leído"));
    bubble_scroll_overlay.add_overlay(&btn_bubble_jump_bottom);

    // La barra de fijados del Modo Burbuja también navega al mensaje exacto.
    {
        let active = Rc::clone(&active_bubble_chat_id);
        let sessions = Rc::clone(&sessions);
        let pinned_cycle = Rc::clone(&pinned_cycle);
        let scroll = bubble_scroll.clone();
        let messages_box = bubble_messages_box.clone();
        let bubble_tg_tx = tg_cmd_tx.clone();
        let pending_navigation = Rc::clone(&pending_navigation);
        let click = GestureClick::new();
        click.connect_released(move |_, _, _, _| {
            let Some(cid) = active.borrow().clone() else {
                return;
            };
            let (pinned_id, count, in_history) = {
                let list = sessions.borrow();
                let Some(chat) = list.iter().find(|chat| chat.id == cid) else {
                    return;
                };
                let id = current_pinned(chat, &pinned_cycle.borrow()).map(|(id, _)| id);
                let in_history = id
                    .as_ref()
                    .is_some_and(|id| chat.messages.iter().any(|message| &message.id == id));
                (id, chat.pinned_messages.len().max(1), in_history)
            };
            let Some(pinned_id) = pinned_id else {
                return;
            };
            if !in_history {
                if cid.starts_with("tg_") {
                    let _ = bubble_tg_tx.send(TelegramCommand::LoadMessageContext {
                        chat_id: cid.clone(),
                        msg_id: pinned_id,
                    });
                }
                return;
            }
            if let Some(widget) = crate::ui::messages::widget_for_message(&messages_box, &pinned_id)
                && let Some(bounds) = widget.compute_bounds(&messages_box)
            {
                let adj = scroll.vadjustment();
                let max = (adj.upper() - adj.page_size()).max(0.0);
                let target =
                    (adj.value() + f64::from(bounds.y()) - adj.page_size() / 3.0).clamp(0.0, max);
                adj.set_value(target);
            } else {
                *pending_navigation.borrow_mut() = Some(pinned_id.clone());
                trigger_refresh();
            }
            let next = (*pinned_cycle.borrow().get(&cid).unwrap_or(&0) + 1) % count;
            pinned_cycle.borrow_mut().insert(cid, next);
            trigger_refresh();
        });
        bubble_pinned_bar.add_controller(click);
    }

    {
        let btn_jump = btn_bubble_jump_bottom.clone();
        let active_bubble_ref = Rc::clone(&active_bubble_chat_id);
        let sessions_ref = Rc::clone(&sessions);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let at_bottom_ref = Rc::clone(&at_bottom);
        let rebuilding_ref = Rc::clone(&is_rebuilding_ui);
        let vadj = bubble_scroll.vadjustment();
        vadj.connect_value_changed(move |adj| {
            let near_bottom = (adj.upper() - adj.page_size() - adj.value()) < 70.0;
            *at_bottom_ref.borrow_mut() = near_bottom;
            btn_jump.set_visible(!near_bottom);
            if near_bottom
                && !*rebuilding_ref.borrow()
                && let Some(cid) = active_bubble_ref.borrow().clone()
            {
                let mut should_send = false;
                if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid) {
                    if s.unread_count > 0 {
                        s.forced_unread = false;
                        s.unread_count = 0;
                        should_send = true;
                    }
                    if let Some(last_m) = s.messages.last() {
                        s.read_inbox_max_id = s.read_inbox_max_id.max(last_m.id.as_i64());
                    }
                }
                if should_send {
                    if cid.starts_with("tg_") {
                        let _ = tg_tx.send(TelegramCommand::MarkAsRead {
                            chat_id: cid.clone(),
                        });
                    }
                    if cid.starts_with("sg_") {
                        let _ = sg_tx.send(SignalCommand::MarkRead {
                            chat_id: cid.clone(),
                        });
                    }
                }
            }
        });
    }
    {
        let bubble_scroll_ref = bubble_scroll.clone();
        let active_bubble_ref = Rc::clone(&active_bubble_chat_id);
        let sessions_ref = Rc::clone(&sessions);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let context_ref = Rc::clone(&history_context);
        btn_bubble_jump_bottom.connect_clicked(move |_| {
            if let Some(cid) = active_bubble_ref.borrow().clone() {
                if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid) {
                    s.forced_unread = false;
                    s.unread_count = 0;
                    s.unread_divider_max_id = None;
                }
                if cid.starts_with("tg_") {
                    let _ = tg_tx.send(TelegramCommand::MarkAsRead {
                        chat_id: cid.clone(),
                    });
                    // «Volver a mensajes recientes»: se está viendo una ventana
                    // de contexto centrada en un fijado antiguo.
                    if context_ref.borrow().as_deref() == Some(cid.as_str()) {
                        *context_ref.borrow_mut() = None;
                        let read_max = sessions_ref
                            .borrow()
                            .iter()
                            .find(|s| s.id == cid)
                            .map(|s| s.read_inbox_max_id)
                            .unwrap_or(0);
                        let _ = tg_tx.send(TelegramCommand::LoadHistory {
                            chat_id: cid.clone(),
                            read_inbox_max_id: read_max,
                        });
                    }
                }
                if cid.starts_with("sg_") {
                    let _ = sg_tx.send(SignalCommand::MarkRead { chat_id: cid });
                }
            }
            scroll_to_bottom_later(&bubble_scroll_ref);
        });
    }

    // Banner de Respuesta / Edición en Modo Burbuja
    let bubble_compose_banner = GtkBox::new(Orientation::Horizontal, 8);
    bubble_compose_banner.add_css_class("compose-banner");
    bubble_compose_banner.set_visible(false);
    let bubble_compose_text_col = GtkBox::new(Orientation::Vertical, 1);
    bubble_compose_text_col.set_hexpand(true);
    let bubble_compose_title = Label::new(None);
    bubble_compose_title.add_css_class("compose-banner-title");
    bubble_compose_title.set_halign(Align::Start);
    bubble_compose_title.set_ellipsize(EllipsizeMode::End);
    let bubble_compose_sub = Label::new(None);
    bubble_compose_sub.add_css_class("compose-banner-sub");
    bubble_compose_sub.set_halign(Align::Start);
    bubble_compose_sub.set_ellipsize(EllipsizeMode::End);
    bubble_compose_text_col.append(&bubble_compose_title);
    bubble_compose_text_col.append(&bubble_compose_sub);
    let btn_cancel_bubble_compose = Button::with_label("×");
    btn_cancel_bubble_compose.add_css_class("icon-btn");
    bubble_compose_banner.append(&bubble_compose_text_col);
    bubble_compose_banner.append(&btn_cancel_bubble_compose);

    let bubble_composer = build_composer(
        Rc::clone(&active_bubble_chat_id),
        tg_cmd_tx.clone(),
        sg_cmd_tx.clone(),
    );
    let bubble_input_row = bubble_composer.row;
    let bubble_entry = bubble_composer.entry;

    chat_panel.append(&bubble_header_box);
    chat_panel.append(&bubble_pinned_bar);
    chat_panel.append(&bubble_scroll_overlay);
    chat_panel.append(&bubble_compose_banner);
    chat_panel.append(&bubble_input_row);

    root_box.append(&dock_box);
    root_box.append(&chat_panel);
    bubble_window.set_child(Some(&root_box));

    // ========================================================================
    // 2. VENTANA PRINCIPAL DE 3 COLUMNAS CON DIVISOR PERSISTENTE (`gtk4::Paned`)
    // ========================================================================
    // Una configuración heredada de un monitor más ancho no debe abrir la
    // ventana fuera de la pantalla actual: se limita antes de crear la ventana.
    let (initial_win_w, initial_win_h) = clamp_window_size(
        config.borrow().win_w,
        config.borrow().win_h,
        config.borrow().x,
        config.borrow().y,
    );
    let initial_col_w = config
        .borrow()
        .contacts_col_w
        .min((initial_win_w - 360).max(MIN_CONTACTS_COL_W));
    {
        let mut cfg = config.borrow_mut();
        cfg.win_w = initial_win_w;
        cfg.win_h = initial_win_h;
        cfg.contacts_col_w = initial_col_w;
    }

    let main_window = ApplicationWindow::builder()
        .application(app)
        .title("Silfo · Mensajería Unificada")
        .default_width(initial_win_w)
        .default_height(initial_win_h)
        .decorated(true)
        .resizable(true)
        .build();
    main_window.add_css_class("main-window-surface");

    let main_3col_box = GtkBox::new(Orientation::Horizontal, 0);
    main_3col_box.set_hexpand(true);
    main_3col_box.set_vexpand(true);

    // Columna 1: Barra lateral de servicios
    let service_sidebar = GtkBox::new(Orientation::Vertical, 10);
    service_sidebar.add_css_class("service-sidebar");
    service_sidebar.set_valign(Align::Fill);

    let btn_collapse_sidebar = Button::with_label("◀");
    btn_collapse_sidebar.add_css_class("icon-btn");
    btn_collapse_sidebar.set_tooltip_text(Some("Ocultar barra de servicios"));
    service_sidebar.append(&btn_collapse_sidebar);

    let btn_top_to_bubble = Button::new();
    btn_top_to_bubble.add_css_class("service-filter-btn");
    btn_top_to_bubble.set_tooltip_text(Some("Pasar a Modo Burbuja Flotante"));
    if let Some(top_bubble_icon) = silfo_icon_image(36) {
        btn_top_to_bubble.set_child(Some(&top_bubble_icon));
    }
    service_sidebar.append(&btn_top_to_bubble);

    let service_buttons_box = GtkBox::new(Orientation::Vertical, 8);
    service_buttons_box.set_vexpand(true);
    service_sidebar.append(&service_buttons_box);

    let btn_nav_chats = Button::with_label("💬");
    btn_nav_chats.add_css_class("service-filter-btn");
    btn_nav_chats.set_tooltip_text(Some("Ir a los chats"));
    let btn_services_nav = Button::with_label("🔗");
    btn_services_nav.add_css_class("service-filter-btn");
    btn_services_nav.set_tooltip_text(Some("Servicios y cuentas"));
    let btn_settings = Button::with_label("⚙️");
    btn_settings.add_css_class("service-filter-btn");
    btn_settings.set_tooltip_text(Some("Configuración"));
    service_sidebar.append(&btn_nav_chats);
    service_sidebar.append(&btn_services_nav);
    service_sidebar.append(&btn_settings);

    // Columna 2: Lista de contactos ajustable y bloqueada contra reajustes automáticos
    let contacts_col = GtkBox::new(Orientation::Vertical, 8);
    contacts_col.add_css_class("contacts-column");
    contacts_col.set_size_request(MIN_CONTACTS_COL_W, -1);

    let contacts_header_row = GtkBox::new(Orientation::Horizontal, 8);
    let contacts_col_title = Label::new(Some("Todos los servicios"));
    contacts_col_title.add_css_class("chat-header-title");
    contacts_col_title.set_halign(Align::Start);
    contacts_col_title.set_hexpand(true);
    contacts_col_title.set_width_chars(1);
    contacts_col_title.set_ellipsize(EllipsizeMode::End);

    let btn_quick_sync_tg = Button::with_label("🔗 Conectar TG");
    btn_quick_sync_tg.add_css_class("icon-btn");
    btn_quick_sync_tg.set_valign(Align::Center);
    btn_quick_sync_tg.set_tooltip_text(Some("Sincronizar tu cuenta real de Telegram"));

    contacts_header_row.append(&contacts_col_title);
    contacts_header_row.append(&btn_quick_sync_tg);

    let category_tab_bar = GtkBox::new(Orientation::Horizontal, 4);
    category_tab_bar.add_css_class("category-tab-bar");

    let btn_tab_direct = Button::with_label("💬 Privados");
    btn_tab_direct.add_css_class("category-tab-btn");
    btn_tab_direct.add_css_class("category-tab-active");
    btn_tab_direct.set_hexpand(true);
    btn_tab_direct.set_tooltip_text(Some("Chats privados"));

    let btn_tab_groups = Button::with_label("👥 Grupos");
    btn_tab_groups.add_css_class("category-tab-btn");
    btn_tab_groups.set_hexpand(true);

    let btn_tab_muted = Button::with_label("🔇 Silenciados");
    btn_tab_muted.add_css_class("category-tab-btn");
    btn_tab_muted.set_hexpand(true);
    btn_tab_muted.set_tooltip_text(Some("Chats silenciados y archivados"));
    // Las tres pestañas comparten el ancho de la columna. Con nombres largos o
    // contadores, el texto se elide antes de recortar toda la columna.
    for tab in [&btn_tab_direct, &btn_tab_groups, &btn_tab_muted] {
        if let Some(label) = tab.child().and_then(|child| child.downcast::<Label>().ok()) {
            label.set_ellipsize(EllipsizeMode::End);
            label.set_width_chars(1);
            label.set_max_width_chars(14);
        }
    }

    category_tab_bar.append(&btn_tab_direct);
    category_tab_bar.append(&btn_tab_groups);
    category_tab_bar.append(&btn_tab_muted);

    let search_entry = Entry::new();
    search_entry.set_placeholder_text(Some("🔍 Buscar contacto o mensaje..."));
    search_entry.add_css_class("msg-entry");

    let contacts_list_box = GtkBox::new(Orientation::Vertical, 2);
    contacts_list_box.set_valign(Align::Start);
    contacts_list_box.set_vexpand(false);

    // `propagate_natural_width(false)` impide que textos largos de chats empujen el divisor de `Paned`
    let contacts_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_width(false)
        .vexpand(true)
        .child(&contacts_list_box)
        .build();

    contacts_col.append(&contacts_header_row);
    contacts_col.append(&search_entry);
    contacts_col.append(&category_tab_bar);
    contacts_col.append(&contacts_scroll);

    // Columna 3: Stack derecho (Conversación Activa vs. Sincronización)
    let right_stack = Stack::new();
    right_stack.set_transition_type(StackTransitionType::Crossfade);
    right_stack.set_hhomogeneous(false);
    right_stack.set_vhomogeneous(false);
    right_stack.set_hexpand(true);
    right_stack.set_vexpand(true);
    right_stack.set_size_request(340, -1);

    // --- Vista A del Stack: Conversación Activa ---
    let win_chat_col = GtkBox::new(Orientation::Vertical, 8);
    win_chat_col.add_css_class("window-chat-column");
    win_chat_col.set_hexpand(true);
    win_chat_col.set_vexpand(true);

    let win_chat_header = GtkBox::new(Orientation::Horizontal, 10);
    win_chat_header.add_css_class("window-chat-header-bar");
    win_chat_header.set_valign(Align::Start);

    let win_header_avatar_box = GtkBox::new(Orientation::Vertical, 0);
    win_header_avatar_box.set_valign(Align::Center);
    win_header_avatar_box.set_halign(Align::Center);

    let win_chat_title_box = GtkBox::new(Orientation::Vertical, 2);
    win_chat_title_box.set_hexpand(true);
    win_chat_title_box.set_valign(Align::Center);

    let win_chat_title = Label::new(Some("Selecciona una conversación"));
    win_chat_title.add_css_class("chat-header-title");
    win_chat_title.set_halign(Align::Start);
    win_chat_title.set_single_line_mode(true);
    win_chat_title.set_width_chars(1);
    win_chat_title.set_ellipsize(EllipsizeMode::End);

    let win_chat_sub = Label::new(Some("Silfo · Modo Ventana"));
    win_chat_sub.add_css_class("chat-header-sub");
    win_chat_sub.set_halign(Align::Start);
    win_chat_sub.set_single_line_mode(true);
    win_chat_sub.set_width_chars(1);
    win_chat_sub.set_ellipsize(EllipsizeMode::End);

    win_chat_title_box.append(&win_chat_title);
    win_chat_title_box.append(&win_chat_sub);

    let btn_call = Button::with_label("📞");
    btn_call.add_css_class("icon-btn");
    btn_call.set_valign(Align::Center);
    btn_call.set_size_request(34, 34);
    btn_call.set_tooltip_text(Some("Llamada de voz"));

    let btn_chat_search = Button::with_label("🔍");
    btn_chat_search.add_css_class("icon-btn");
    btn_chat_search.set_valign(Align::Center);
    btn_chat_search.set_size_request(34, 34);
    btn_chat_search.set_tooltip_text(Some("Buscar en esta conversación"));

    // Botón `⋮` del encabezado con Popover para Archivar, Silenciar, Marcar no leído, Vaciar o Eliminar chat
    let btn_chat_more = MenuButton::new();
    btn_chat_more.set_label("⋮");
    btn_chat_more.add_css_class("icon-menu-btn");
    btn_chat_more.set_valign(Align::Center);
    btn_chat_more.set_size_request(34, 34);
    btn_chat_more.set_always_show_arrow(false);
    btn_chat_more.set_tooltip_text(Some(
        "Opciones del chat (Archivar, Silenciar, Vaciar, Eliminar)",
    ));

    win_chat_header.append(&win_header_avatar_box);
    win_chat_header.append(&win_chat_title_box);
    win_chat_header.append(&btn_chat_search);
    win_chat_header.append(&btn_call);
    win_chat_header.append(&btn_chat_more);

    let win_search_bar = GtkBox::new(Orientation::Horizontal, 6);
    win_search_bar.set_visible(false);
    let win_search_entry = Entry::new();
    win_search_entry.set_placeholder_text(Some("Buscar en esta conversación..."));
    win_search_entry.add_css_class("msg-entry");
    win_search_entry.set_hexpand(true);
    let win_search_count = Label::new(None);
    win_search_count.add_css_class("chat-header-sub");
    win_search_bar.append(&win_search_entry);
    win_search_bar.append(&win_search_count);

    // Barra de mensaje fijado, debajo del encabezado de la Columna 3.
    let win_pinned_bar = GtkBox::new(Orientation::Horizontal, 8);
    win_pinned_bar.add_css_class("pinned-message-bar");
    win_pinned_bar.set_visible(false);
    let win_pinned_text_col = GtkBox::new(Orientation::Vertical, 1);
    win_pinned_text_col.set_hexpand(true);
    let win_pinned_title = Label::new(Some("Mensaje fijado"));
    win_pinned_title.add_css_class("pinned-message-title");
    win_pinned_title.set_halign(Align::Start);
    let win_pinned_preview = Label::new(None);
    win_pinned_preview.add_css_class("pinned-message-preview");
    win_pinned_preview.set_halign(Align::Start);
    win_pinned_preview.set_single_line_mode(true);
    win_pinned_preview.set_width_chars(1);
    win_pinned_preview.set_ellipsize(EllipsizeMode::End);
    win_pinned_text_col.append(&win_pinned_title);
    win_pinned_text_col.append(&win_pinned_preview);
    let btn_unpin_bar = Button::with_label("✕");
    btn_unpin_bar.add_css_class("icon-btn");
    btn_unpin_bar.set_valign(Align::Center);
    btn_unpin_bar.set_tooltip_text(Some("Desfijar mensaje"));
    win_pinned_bar.append(&win_pinned_text_col);
    win_pinned_bar.append(&btn_unpin_bar);

    {
        let bar = win_search_bar.clone();
        let entry = win_search_entry.clone();
        btn_chat_search.connect_clicked(move |_| {
            let show = !bar.is_visible();
            bar.set_visible(show);
            if show {
                entry.grab_focus();
            } else {
                entry.set_text("");
            }
        });
    }
    {
        let query = Rc::clone(&window_chat_search);
        let count = win_search_count.clone();
        let remote = Rc::clone(&remote_search);
        let generation = Rc::clone(&search_generation);
        let active = Rc::clone(&active_window_chat_id);
        let tg_tx = tg_cmd_tx.clone();
        win_search_entry.connect_changed(move |entry| {
            let text = entry.text().to_string();
            *query.borrow_mut() = text.to_lowercase();
            let next = generation.get().wrapping_add(1);
            generation.set(next);
            {
                let mut state = remote.borrow_mut();
                state.generation = next;
                // Los resultados de la consulta anterior no deben verse mientras
                // llega la nueva (evita parpadeos de resultados obsoletos).
                state.results.clear();
                state.error = None;
                state.query = text.to_lowercase();
                state.loading = !text.trim().is_empty();
            }
            if text.trim().is_empty() {
                count.set_text("");
                trigger_refresh();
                return;
            }
            count.set_text("Buscando…");
            trigger_refresh();
            let remote_cb = Rc::clone(&remote);
            let gen_cb = Rc::clone(&generation);
            let active_cb = Rc::clone(&active);
            let tg_tx_cb = tg_tx.clone();
            let needle = text.trim().to_string();
            // Debounce: varias pulsaciones rápidas solo lanzan una consulta.
            glib::timeout_add_local_once(Duration::from_millis(360), move || {
                if gen_cb.get() != next {
                    return;
                }
                let Some(chat_id) = active_cb.borrow().clone() else {
                    return;
                };
                if !chat_id.starts_with("tg_") {
                    return;
                }
                remote_cb.borrow_mut().chat_id = Some(chat_id.clone());
                let _ = tg_tx_cb.send(TelegramCommand::SearchMessages {
                    chat_id,
                    query: needle,
                    generation: next,
                });
            });
        });
    }

    // Desfijar desde la barra superior del chat.
    {
        let active = Rc::clone(&active_window_chat_id);
        let sessions = Rc::clone(&sessions);
        let pinned_cycle = Rc::clone(&pinned_cycle);
        let tg_tx = tg_cmd_tx.clone();
        btn_unpin_bar.connect_clicked(move |_| {
            if let Some(cid) = active.borrow().clone()
                && let Some(chat) = sessions.borrow_mut().iter_mut().find(|c| c.id == cid)
            {
                let current = chat
                    .pinned_messages
                    .get(*pinned_cycle.borrow().get(&cid).unwrap_or(&0))
                    .map(|(id, _)| id.clone())
                    .or_else(|| chat.pinned_msg_id.clone());
                chat.pinned_messages.clear();
                chat.pinned_msg_id = None;
                chat.pinned_preview = None;
                pinned_cycle.borrow_mut().remove(&cid);
                if cid.starts_with("tg_") {
                    let _ = tg_tx.send(TelegramCommand::SetPinnedMessage {
                        chat_id: cid.clone(),
                        msg_id: None,
                    });
                    let _ = current;
                }
            }
            trigger_refresh();
        });
    }

    let win_messages_box = GtkBox::new(Orientation::Vertical, 8);
    win_messages_box.set_vexpand(true);

    let win_messages_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_width(false)
        .vexpand(true)
        .child(&win_messages_box)
        .build();

    let win_scroll_overlay = Overlay::new();
    win_scroll_overlay.set_vexpand(true);
    win_scroll_overlay.set_child(Some(&win_messages_scroll));

    // Saltar al mensaje fijado desde la barra. Nunca avanza al siguiente si la
    // navegación no se pudo completar.
    {
        let active = Rc::clone(&active_window_chat_id);
        let sessions = Rc::clone(&sessions);
        let pinned_cycle = Rc::clone(&pinned_cycle);
        let scroll = win_messages_scroll.clone();
        let messages_box = win_messages_box.clone();
        let tg_tx = tg_cmd_tx.clone();
        let pending_navigation = Rc::clone(&pending_navigation);
        let chat_search = Rc::clone(&window_chat_search);
        let search_entry = win_search_entry.clone();
        let remote = Rc::clone(&remote_search);
        let click = GestureClick::new();
        click.connect_released(move |_, _, _, _| {
            let Some(cid) = active.borrow().clone() else {
                return;
            };
            let (pinned_id, count, in_history) = {
                let list = sessions.borrow();
                let Some(chat) = list.iter().find(|chat| chat.id == cid) else {
                    return;
                };
                let index = *pinned_cycle.borrow().get(&cid).unwrap_or(&0);
                let id = chat
                    .pinned_messages
                    .get(index)
                    .map(|(id, _)| id.clone())
                    .or_else(|| chat.pinned_msg_id.clone());
                let in_history = id
                    .as_ref()
                    .is_some_and(|id| chat.messages.iter().any(|message| &message.id == id));
                (id, chat.pinned_messages.len().max(1), in_history)
            };
            let Some(pinned_id) = pinned_id else {
                return;
            };
            if !in_history {
                // Fuera del historial cargado: recuperar contexto por ID. El
                // evento `MessageContextLoaded` hará el desplazamiento real.
                if cid.starts_with("tg_") {
                    let _ = tg_tx.send(TelegramCommand::LoadMessageContext {
                        chat_id: cid.clone(),
                        msg_id: pinned_id,
                    });
                }
                return;
            }
            // Posición real del widget del mensaje fijado, con reserva de un
            // tercio de pantalla para que quede visible y no pegado al borde.
            if let Some(widget) = crate::ui::messages::widget_for_message(&messages_box, &pinned_id)
                && let Some(bounds) = widget.compute_bounds(&messages_box)
            {
                let adj = scroll.vadjustment();
                let max = (adj.upper() - adj.page_size()).max(0.0);
                let target =
                    (adj.value() + f64::from(bounds.y()) - adj.page_size() / 3.0).clamp(0.0, max);
                adj.set_value(target);
            } else {
                // Si el chat está en modo resultados de búsqueda, el fijado
                // puede existir en el modelo pero no estar pintado. Se limpia
                // la consulta y el refresco montará el historial completo.
                if !chat_search.borrow().is_empty() {
                    chat_search.borrow_mut().clear();
                    search_entry.set_text("");
                    *remote.borrow_mut() = RemoteSearchState::default();
                }
                *pending_navigation.borrow_mut() = Some(pinned_id.clone());
                trigger_refresh();
            }
            let next = (*pinned_cycle.borrow().get(&cid).unwrap_or(&0) + 1) % count;
            pinned_cycle.borrow_mut().insert(cid, next);
            trigger_refresh();
        });
        win_pinned_preview.add_controller(click);
    }

    let btn_win_jump_bottom = Button::with_label("↓");
    btn_win_jump_bottom.add_css_class("scroll-bottom-btn");
    btn_win_jump_bottom.set_halign(Align::End);
    btn_win_jump_bottom.set_valign(Align::End);
    btn_win_jump_bottom.set_visible(false);
    btn_win_jump_bottom
        .set_tooltip_text(Some("Ir al final de la conversación y marcar como leído"));
    win_scroll_overlay.add_overlay(&btn_win_jump_bottom);

    {
        let btn_jump = btn_win_jump_bottom.clone();
        let active_win_ref = Rc::clone(&active_window_chat_id);
        let sessions_ref = Rc::clone(&sessions);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let at_bottom_ref = Rc::clone(&at_bottom);
        let rebuilding_ref = Rc::clone(&is_rebuilding_ui);
        let vadj = win_messages_scroll.vadjustment();
        vadj.connect_value_changed(move |adj| {
            let near_bottom = (adj.upper() - adj.page_size() - adj.value()) < 80.0;
            *at_bottom_ref.borrow_mut() = near_bottom;
            btn_jump.set_visible(!near_bottom);
            if near_bottom
                && !*rebuilding_ref.borrow()
                && let Some(cid) = active_win_ref.borrow().clone()
            {
                let mut should_send = false;
                if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid) {
                    if s.unread_count > 0 {
                        s.forced_unread = false;
                        s.unread_count = 0;
                        should_send = true;
                    }
                    if let Some(last_m) = s.messages.last() {
                        s.read_inbox_max_id = s.read_inbox_max_id.max(last_m.id.as_i64());
                    }
                }
                if should_send {
                    if cid.starts_with("tg_") {
                        let _ = tg_tx.send(TelegramCommand::MarkAsRead {
                            chat_id: cid.clone(),
                        });
                    }
                    if cid.starts_with("sg_") {
                        let _ = sg_tx.send(SignalCommand::MarkRead {
                            chat_id: cid.clone(),
                        });
                    }
                }
            }
        });
    }
    {
        let win_scroll_ref = win_messages_scroll.clone();
        let active_win_ref = Rc::clone(&active_window_chat_id);
        let sessions_ref = Rc::clone(&sessions);
        let tg_tx = tg_cmd_tx.clone();
        let sg_tx = sg_cmd_tx.clone();
        let context_ref = Rc::clone(&history_context);
        btn_win_jump_bottom.connect_clicked(move |_| {
            if let Some(cid) = active_win_ref.borrow().clone() {
                if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid) {
                    s.forced_unread = false;
                    s.unread_count = 0;
                    s.unread_divider_max_id = None;
                }
                if cid.starts_with("tg_") {
                    let _ = tg_tx.send(TelegramCommand::MarkAsRead {
                        chat_id: cid.clone(),
                    });
                    if context_ref.borrow().as_deref() == Some(cid.as_str()) {
                        *context_ref.borrow_mut() = None;
                        let read_max = sessions_ref
                            .borrow()
                            .iter()
                            .find(|s| s.id == cid)
                            .map(|s| s.read_inbox_max_id)
                            .unwrap_or(0);
                        let _ = tg_tx.send(TelegramCommand::LoadHistory {
                            chat_id: cid.clone(),
                            read_inbox_max_id: read_max,
                        });
                    }
                }
                if cid.starts_with("sg_") {
                    let _ = sg_tx.send(SignalCommand::MarkRead { chat_id: cid });
                }
            }
            scroll_to_bottom_later(&win_scroll_ref);
        });
    }

    // Banner de Respuesta / Edición encima de la barra de entrada en Modo Ventana
    let win_compose_banner = GtkBox::new(Orientation::Horizontal, 8);
    win_compose_banner.add_css_class("compose-banner");
    win_compose_banner.set_visible(false);
    let win_compose_text_col = GtkBox::new(Orientation::Vertical, 1);
    win_compose_text_col.set_hexpand(true);
    let win_compose_title = Label::new(None);
    win_compose_title.add_css_class("compose-banner-title");
    win_compose_title.set_halign(Align::Start);
    win_compose_title.set_ellipsize(EllipsizeMode::End);
    let win_compose_sub = Label::new(None);
    win_compose_sub.add_css_class("compose-banner-sub");
    win_compose_sub.set_halign(Align::Start);
    win_compose_sub.set_ellipsize(EllipsizeMode::End);
    win_compose_text_col.append(&win_compose_title);
    win_compose_text_col.append(&win_compose_sub);
    let btn_cancel_win_compose = Button::with_label("×");
    btn_cancel_win_compose.add_css_class("icon-btn");
    btn_cancel_win_compose.set_tooltip_text(Some("Cancelar respuesta o edición"));
    win_compose_banner.append(&win_compose_text_col);
    win_compose_banner.append(&btn_cancel_win_compose);

    let window_composer = build_composer(
        Rc::clone(&active_window_chat_id),
        tg_cmd_tx.clone(),
        sg_cmd_tx.clone(),
    );
    let win_input_row = window_composer.row;
    let win_entry = window_composer.entry;

    win_chat_col.append(&win_chat_header);
    win_chat_col.append(&win_search_bar);
    win_chat_col.append(&win_pinned_bar);
    win_chat_col.append(&win_scroll_overlay);
    win_chat_col.append(&win_compose_banner);
    win_chat_col.append(&win_input_row);

    // --- Vista B del Stack derecho: sin conversación seleccionada ---
    let home_placeholder = GtkBox::new(Orientation::Vertical, 10);
    home_placeholder.add_css_class("window-chat-column");
    home_placeholder.set_valign(Align::Center);
    home_placeholder.set_halign(Align::Center);
    let home_icon = Label::new(Some("💬"));
    home_icon.add_css_class("empty-state-icon");
    let home_title = Label::new(Some("Selecciona una conversación"));
    home_title.add_css_class("empty-state-title");
    let home_sub = Label::new(Some(
        "Elige un chat de la lista o abre Servicios para conectar una cuenta.",
    ));
    home_sub.add_css_class("empty-state-sub");
    home_sub.set_wrap(true);
    home_sub.set_justify(Justification::Center);
    let btn_open_services = Button::with_label("Abrir Servicios");
    btn_open_services.add_css_class("icon-btn");
    home_placeholder.append(&home_icon);
    home_placeholder.append(&home_title);
    home_placeholder.append(&home_sub);
    home_placeholder.append(&btn_open_services);

    right_stack.add_named(&win_chat_col, Some("chat"));
    right_stack.add_named(&home_placeholder, Some("home"));
    right_stack.set_visible_child_name("chat");

    // ========================================================================
    // PANTALLAS: Bienvenida, Servicios, Chats y Configuración
    // ========================================================================
    let app_stack = Stack::new();
    app_stack.set_transition_type(StackTransitionType::Crossfade);
    app_stack.set_hexpand(true);
    app_stack.set_vexpand(true);

    // --- 1. Bienvenida ---
    let welcome_page = GtkBox::new(Orientation::Vertical, 14);
    welcome_page.set_valign(Align::Center);
    welcome_page.set_halign(Align::Center);
    welcome_page.set_margin_top(24);
    welcome_page.set_margin_bottom(24);
    welcome_page.set_margin_start(24);
    welcome_page.set_margin_end(24);
    let welcome_logo = Label::new(Some("💬"));
    welcome_logo.add_css_class("empty-state-icon");
    let welcome_title = Label::new(Some("Bienvenido a Silfo"));
    welcome_title.add_css_class("chat-header-title");
    let welcome_text = Label::new(Some(
        "Silfo reúne Telegram, Signal, WhatsApp, Messenger y Discord en una sola ventana. Cada cliente es independiente: si uno se desconecta, los demás siguen funcionando, y cerrar una sesión no afecta a las demás.",
    ));
    welcome_text.add_css_class("chat-header-sub");
    welcome_text.set_wrap(true);
    welcome_text.set_justify(Justification::Center);
    welcome_text.set_max_width_chars(64);
    let welcome_hint = Label::new(Some(
        "Todo el historial se guarda localmente. Puedes conectar solo los servicios que uses.",
    ));
    welcome_hint.add_css_class("chat-header-sub");
    welcome_hint.set_wrap(true);
    welcome_hint.set_justify(Justification::Center);
    welcome_hint.set_max_width_chars(64);
    let btn_welcome_start = Button::with_label("Conectar mis servicios");
    btn_welcome_start.add_css_class("send-btn");
    welcome_page.append(&welcome_logo);
    welcome_page.append(&welcome_title);
    welcome_page.append(&welcome_text);
    welcome_page.append(&welcome_hint);
    welcome_page.append(&btn_welcome_start);

    // --- 2. Servicios: selector + panel propio por cliente ---
    let services_page = GtkBox::new(Orientation::Horizontal, 14);
    services_page.set_margin_top(14);
    services_page.set_margin_bottom(14);
    services_page.set_margin_start(14);
    services_page.set_margin_end(14);

    let services_nav = GtkBox::new(Orientation::Vertical, 8);
    services_nav.set_size_request(230, -1);
    let services_nav_title = Label::new(Some("Servicios"));
    services_nav_title.add_css_class("chat-header-title");
    services_nav_title.set_halign(Align::Start);
    let services_nav_hint = Label::new(Some(
        "Cada servicio tiene su propia sesión, su QR y sus chats.",
    ));
    services_nav_hint.add_css_class("chat-header-sub");
    services_nav_hint.set_halign(Align::Start);
    services_nav_hint.set_wrap(true);
    services_nav.append(&services_nav_title);
    services_nav.append(&services_nav_hint);
    let btn_services_back = Button::with_label("← Volver a los chats");
    btn_services_back.add_css_class("icon-btn");
    {
        let app_stack = app_stack.downgrade();
        btn_services_back.connect_clicked(move |_| {
            if let Some(stack) = app_stack.upgrade() {
                stack.set_visible_child_name("chats");
            }
        });
    }
    services_nav.append(&btn_services_back);

    let services_detail = Stack::new();
    services_detail.set_transition_type(StackTransitionType::Crossfade);
    services_detail.set_hexpand(true);
    services_detail.set_vexpand(true);

    let mut panels: HashMap<BackendKind, AuthPanel> = HashMap::new();
    for backend in BACKENDS {
        let page_name = auth_page_name(backend.kind);
        let page_box = GtkBox::new(Orientation::Vertical, 10);
        page_box.set_margin_top(6);
        page_box.set_margin_bottom(6);
        page_box.set_margin_start(6);
        page_box.set_margin_end(6);

        if let Some((card, panel)) = build_auth_panel(
            backend,
            &accounts,
            &handles,
            &sessions,
            &active_window_chat_id,
            &active_bubble_chat_id,
            &app_stack.downgrade(),
            &right_stack.downgrade(),
            &tg_cmd_tx,
        ) {
            page_box.append(&card);
            panels.insert(backend.kind, panel);
        } else {
            let card = GtkBox::new(Orientation::Vertical, 8);
            card.add_css_class("sync-card");
            let title = Label::new(Some(backend.name));
            title.add_css_class("chat-header-title");
            title.set_halign(Align::Start);
            let detail = Label::new(Some(&format!(
                "Próximamente · Fase {} · {}",
                backend.phase, backend.transport
            )));
            detail.add_css_class("chat-header-sub");
            detail.set_halign(Align::Start);
            detail.set_wrap(true);
            card.append(&title);
            card.append(&detail);
            page_box.append(&card);
        }

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_width(false)
            .hexpand(true)
            .vexpand(true)
            .child(&page_box)
            .build();
        services_detail.add_named(&scroll, Some(page_name));

        let nav_btn = Button::new();
        nav_btn.add_css_class("account-row");
        nav_btn.set_halign(Align::Fill);
        let nav_box = GtkBox::new(Orientation::Horizontal, 10);
        if let Some(icon) = brand_icon_image(backend.kind, 24) {
            nav_box.append(&icon);
        }
        let nav_label = Label::new(Some(backend.name));
        nav_label.set_halign(Align::Start);
        nav_label.set_hexpand(true);
        nav_box.append(&nav_label);
        let nav_state = Label::new(Some(if backend.status == BackendStatus::Implemented {
            "Disponible"
        } else {
            "Próximamente"
        }));
        nav_state.add_css_class("chat-header-sub");
        nav_box.append(&nav_state);
        nav_btn.set_child(Some(&nav_box));
        {
            let detail = services_detail.downgrade();
            let target = page_name.to_string();
            nav_btn.connect_clicked(move |_| {
                if let Some(stack) = detail.upgrade() {
                    stack.set_visible_child_name(&target);
                }
            });
        }
        services_nav.append(&nav_btn);
    }
    services_detail.set_visible_child_name(auth_page_name(BackendKind::Telegram));
    services_page.append(&services_nav);
    services_page.append(&services_detail);
    let auth_panels: Rc<HashMap<BackendKind, AuthPanel>> = Rc::new(panels);

    // --- 4. Configuración ---
    let settings_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_width(false)
        .hexpand(true)
        .vexpand(true)
        .build();
    let settings_container = GtkBox::new(Orientation::Vertical, 14);
    settings_container.add_css_class("window-chat-column");
    settings_container.set_margin_top(14);
    settings_container.set_margin_bottom(14);
    settings_container.set_margin_start(14);
    settings_container.set_margin_end(14);
    let settings_title = Label::new(Some("⚙️ Configuración"));
    settings_title.add_css_class("chat-header-title");
    settings_title.set_halign(Align::Start);
    let settings_nav = GtkBox::new(Orientation::Horizontal, 8);
    let btn_settings_chats = Button::with_label("← Chats");
    btn_settings_chats.add_css_class("icon-btn");
    let btn_settings_services = Button::with_label("Servicios");
    btn_settings_services.add_css_class("icon-btn");
    settings_nav.append(&btn_settings_chats);
    settings_nav.append(&btn_settings_services);
    settings_container.append(&settings_title);
    settings_container.append(&settings_nav);
    {
        let app_stack = app_stack.downgrade();
        btn_settings_chats.connect_clicked(move |_| {
            if let Some(stack) = app_stack.upgrade() {
                stack.set_visible_child_name("chats");
            }
        });
    }
    {
        let app_stack = app_stack.downgrade();
        btn_settings_services.connect_clicked(move |_| {
            if let Some(stack) = app_stack.upgrade() {
                stack.set_visible_child_name("services");
            }
        });
    }

    let prefs_card = GtkBox::new(Orientation::Vertical, 8);
    prefs_card.add_css_class("sync-card");
    let prefs_title = Label::new(Some("🫧 Preferencias de Silfo"));
    prefs_title.add_css_class("chat-header-title");
    prefs_title.set_halign(Align::Start);
    let prefs_row = GtkBox::new(Orientation::Horizontal, 8);
    let btn_toggle_dir = Button::with_label(config.borrow().direction.toggle_label());
    btn_toggle_dir.add_css_class("icon-btn");
    let btn_restore_dismissed = Button::with_label("Restaurar burbujas ocultas");
    btn_restore_dismissed.add_css_class("icon-btn");
    prefs_row.append(&btn_toggle_dir);
    prefs_row.append(&btn_restore_dismissed);
    prefs_card.append(&prefs_title);
    prefs_card.append(&prefs_row);
    settings_container.append(&prefs_card);

    let storage_card = GtkBox::new(Orientation::Vertical, 8);
    storage_card.add_css_class("sync-card");
    let storage_title = Label::new(Some("🔐 Almacenamiento y privacidad"));
    storage_title.add_css_class("chat-header-title");
    storage_title.set_halign(Align::Start);
    let storage_text = Label::new(Some(&format!(
        "Configuración: {}\nDatos y sesiones: {}\n\nEl historial se guarda cifrado y separado por servicio. Limpiar caché no cierra sesiones, no borra mensajes ni toca Signal.",
        PersistedConfig::config_dir().display(),
        PersistedConfig::data_dir().display()
    )));
    storage_text.add_css_class("chat-header-sub");
    storage_text.set_halign(Align::Start);
    storage_text.set_wrap(true);
    storage_text.set_selectable(true);
    storage_card.append(&storage_title);
    storage_card.append(&storage_text);

    let storage_usage = Label::new(None);
    storage_usage.add_css_class("chat-header-sub");
    storage_usage.set_halign(Align::Start);
    storage_usage.set_wrap(true);
    let storage_result = Label::new(None);
    storage_result.add_css_class("chat-header-sub");
    storage_result.set_halign(Align::Start);
    storage_result.set_wrap(true);

    let update_storage_usage: Rc<dyn Fn()> = {
        let label = storage_usage.clone();
        Rc::new(move || {
            let (avatar_bytes, _) = dir_usage(&PersistedConfig::avatars_dir());
            let (media_bytes, media_parts) = dir_usage(&PersistedConfig::media_dir());
            label.set_text(&format!(
                "Imágenes de perfil: {}\nMultimedia: {}\nArchivos temporales (.part): {}",
                human_size(avatar_bytes),
                human_size(media_bytes),
                human_size(media_parts),
            ));
        })
    };
    update_storage_usage();
    storage_card.append(&storage_usage);

    let storage_actions = GtkBox::new(Orientation::Horizontal, 8);
    let btn_clear_avatars = Button::with_label("Limpiar imágenes de perfil");
    btn_clear_avatars.add_css_class("icon-btn");
    let btn_clear_media = Button::with_label("Limpiar caché multimedia");
    btn_clear_media.add_css_class("icon-btn");
    storage_actions.append(&btn_clear_avatars);
    storage_actions.append(&btn_clear_media);
    storage_card.append(&storage_actions);
    storage_card.append(&storage_result);

    {
        // Solo avatares: se separa de la multimedia para no perder fotos,
        // vídeos o notas de voz ya descargadas en las conversaciones.
        let sessions_ref = Rc::clone(&sessions);
        let tg_tx = tg_cmd_tx.clone();
        let usage = Rc::clone(&update_storage_usage);
        let result = storage_result.clone();
        let parent = main_window.clone();
        btn_clear_avatars.connect_clicked(move |_| {
            let dialog = gtk4::AlertDialog::builder()
                .message("¿Limpiar imágenes de perfil?")
                .detail("Se borran solo los avatares descargados. No se tocan sesiones, mensajes ni configuración. Los avatares visibles se volverán a pedir a Telegram.")
                .build();
            let sessions_cb = Rc::clone(&sessions_ref);
            let tg_cb = tg_tx.clone();
            let usage_cb = Rc::clone(&usage);
            let result_cb = result.clone();
            dialog.choose(Some(&parent), None::<&gtk4::gio::Cancellable>, move |_| {
                let freed = clear_cache_dir(&PersistedConfig::avatars_dir());
                for chat in sessions_cb.borrow_mut().iter_mut() {
                    if chat.id.starts_with("tg_") {
                        chat.avatar_path = None;
                        let _ = tg_cb.send(TelegramCommand::EnsureAvatar {
                            chat_id: chat.id.clone(),
                        });
                    }
                }
                result_cb.set_text(&format!(
                    "Imágenes de perfil limpiadas · {} liberados",
                    human_size(freed)
                ));
                usage_cb();
                trigger_refresh();
            });
        });
    }
    {
        // Multimedia: las referencias `image_path` de la UI se invalidan para
        // que no apunten a archivos recién borrados; los efímeros pendientes no
        // se descargan solos, solo se limpia lo ya cacheado.
        let sessions_ref = Rc::clone(&sessions);
        let usage = Rc::clone(&update_storage_usage);
        let result = storage_result.clone();
        let parent = main_window.clone();
        btn_clear_media.connect_clicked(move |_| {
            let dialog = gtk4::AlertDialog::builder()
                .message("¿Limpiar caché multimedia?")
                .detail("Se borran fotos, vídeos, audios y notas de voz descargados. No se tocan sesiones, historiales ni mensajes. Se volverán a descargar al abrirlos.")
                .build();
            let sessions_cb = Rc::clone(&sessions_ref);
            let usage_cb = Rc::clone(&usage);
            let result_cb = result.clone();
            dialog.choose(Some(&parent), None::<&gtk4::gio::Cancellable>, move |_| {
                let freed = clear_cache_dir(&PersistedConfig::media_dir());
                for chat in sessions_cb.borrow_mut().iter_mut() {
                    if !chat.id.starts_with("tg_") {
                        continue;
                    }
                    for message in &mut chat.messages {
                        if message.image_path.is_some() {
                            message.image_path = None;
                            message.media_state = MediaDownloadState::NotStarted;
                        }
                    }
                }
                result_cb.set_text(&format!(
                    "Caché multimedia limpiada · {} liberados",
                    human_size(freed)
                ));
                usage_cb();
                trigger_refresh();
            });
        });
    }
    settings_container.append(&storage_card);

    settings_scroll.set_child(Some(&settings_container));

    // Divisor horizontal (`gtk4::Paned`) cuyo ancho se guarda al instante cuando lo arrastras
    // y nunca se reajusta solo al cambiar de chat.
    let main_paned = Paned::new(Orientation::Horizontal);
    main_paned.add_css_class("main-chat-paned");
    main_paned.set_hexpand(true);
    main_paned.set_vexpand(true);
    main_paned.set_wide_handle(true);
    main_paned.set_start_child(Some(&contacts_col));
    main_paned.set_resize_start_child(false);
    // La lista de chats conserva su ancho mínimo: con `shrink_start_child`,
    // la columna de la derecha (especialmente la página de bienvenida) podía
    // empujarla hasta dejar «Silenciados» recortado.
    main_paned.set_shrink_start_child(false);
    main_paned.set_end_child(Some(&right_stack));
    main_paned.set_resize_end_child(true);
    main_paned.set_shrink_end_child(true);
    main_paned.set_position(initial_col_w);

    {
        let cfg_paned = Rc::clone(&config);
        let rebuilding_paned = Rc::clone(&is_rebuilding_panel_or_ui(&is_rebuilding_ui));
        let main_win_paned = main_window.clone();
        main_paned.connect_position_notify(move |paned| {
            if *rebuilding_paned.borrow()
                || !main_win_paned.is_visible()
                || main_win_paned.width() < 400
            {
                return;
            }
            let pos = paned.position();
            let usable_max = (main_win_paned.width() - 360).max(MIN_CONTACTS_COL_W);
            if (MIN_CONTACTS_COL_W..=MAX_CONTACTS_COL_W.min(usable_max)).contains(&pos) {
                let mut cfg = cfg_paned.borrow_mut();
                if cfg.contacts_col_w != pos {
                    cfg.contacts_col_w = pos;
                    cfg.save();
                }
            }
        });
    }

    {
        // La posición inicial se aplica cuando el `Paned` ya está mapeado; antes
        // de realizarse, GTK puede recalcularla con el tamaño natural de la lista.
        let cfg_map = Rc::clone(&config);
        let applied = Rc::new(std::cell::Cell::new(false));
        main_paned.connect_map(move |paned| {
            if applied.replace(true) {
                return;
            }
            let pos = cfg_map.borrow().contacts_col_w;
            let paned = paned.clone();
            glib::idle_add_local_once(move || paned.set_position(pos));
        });
    }
    {
        // Si el monitor o la ventana cambian de tamaño, el divisor guardado deja
        // de caber: se recorta al espacio disponible sin tocar el valor de la
        // configuración hasta que el usuario lo arrastre o cierre la ventana.
        let paned_resize = main_paned.clone();
        let clamp_paned = move |window: &ApplicationWindow| {
            let usable = (window.width() - 360).max(MIN_CONTACTS_COL_W);
            if paned_resize.position() > usable {
                paned_resize.set_position(usable);
            }
        };
        let clamp_width = clamp_paned.clone();
        main_window.connect_notify_local(Some("default-width"), move |window, _| {
            clamp_width(window);
        });
        // También al redimensionar el usuario o al cambiar de monitor.
        main_window.connect_notify_local(Some("width"), move |window, _| {
            clamp_paned(window);
        });
    }
    {
        // Se guarda el tamaño real de la ventana al cerrar, no el valor obsoleto
        // que podía exceder el monitor.
        let cfg_close = Rc::clone(&config);
        main_window.connect_close_request(move |window| {
            let width = window.width();
            let height = window.height();
            if width > 400 && height > 300 {
                let (width, height) =
                    clamp_window_size(width, height, cfg_close.borrow().x, cfg_close.borrow().y);
                let mut cfg = cfg_close.borrow_mut();
                cfg.win_w = width;
                cfg.win_h = height;
                cfg.save();
            }
            glib::Propagation::Proceed
        });
    }

    let btn_restore_sidebar = Button::with_label("▶");
    btn_restore_sidebar.add_css_class("icon-btn");
    btn_restore_sidebar.set_valign(Align::Start);
    btn_restore_sidebar.set_tooltip_text(Some("Mostrar barra de servicios"));
    btn_restore_sidebar.set_visible(config.borrow().sidebar_hidden);
    service_sidebar.set_visible(!config.borrow().sidebar_hidden);

    main_3col_box.append(&btn_restore_sidebar);
    main_3col_box.append(&service_sidebar);
    main_3col_box.append(&main_paned);

    {
        let sidebar = service_sidebar.clone();
        let restore = btn_restore_sidebar.clone();
        let config = Rc::clone(&config);
        btn_collapse_sidebar.connect_clicked(move |_| {
            sidebar.set_visible(false);
            restore.set_visible(true);
            let mut cfg = config.borrow_mut();
            cfg.sidebar_hidden = true;
            cfg.save();
        });
    }
    {
        let sidebar = service_sidebar.clone();
        let restore = btn_restore_sidebar.clone();
        let config = Rc::clone(&config);
        btn_restore_sidebar.connect_clicked(move |_| {
            sidebar.set_visible(true);
            restore.set_visible(false);
            let mut cfg = config.borrow_mut();
            cfg.sidebar_hidden = false;
            cfg.save();
        });
    }

    app_stack.add_named(&welcome_page, Some("welcome"));
    app_stack.add_named(&services_page, Some("services"));
    app_stack.add_named(&main_3col_box, Some("chats"));
    app_stack.add_named(&settings_scroll, Some("settings"));
    let initial_page = if start_in_chats {
        "chats"
    } else if config.borrow().welcome_seen {
        "services"
    } else {
        "welcome"
    };
    app_stack.set_visible_child_name(initial_page);
    main_window.set_child(Some(&app_stack));

    // ========================================================================
    // 3. FUNCIONES DE CÁLCULO DE COLISIONES Y SINCRONIZACIÓN DE UI
    // ========================================================================
    let recalculate_layout = make_recalculate_layout(
        &bubble_window,
        &config,
        &expanded,
        &active_bubble_chat_id,
        &is_resizing_panel,
        &root_box,
        &dock_box,
        &strip_box,
        &master_overlay,
        &chat_panel,
    );
    {
        let sessions = Rc::clone(&sessions);
        let config = Rc::clone(&config);
        let expanded = Rc::clone(&expanded);
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let active_window_chat_id = Rc::clone(&active_window_chat_id);
        let active_service_filter = Rc::clone(&active_service_filter);
        let active_center_tab = Rc::clone(&active_center_tab);
        let search_query = Rc::clone(&search_query);
        let tg_connected = Rc::clone(&tg_connected);
        let accounts = Rc::clone(&accounts);
        let auth_panels = Rc::clone(&auth_panels);
        let app_stack = app_stack.clone();
        let tg_cmd_tx = tg_cmd_tx.clone();
        let sg_cmd_tx = sg_cmd_tx.clone();
        let is_rebuilding_ui = Rc::clone(&is_rebuilding_ui);
        let win_unread_anchor = Rc::clone(&win_unread_anchor);
        let bubble_unread_anchor = Rc::clone(&bubble_unread_anchor);
        let window_compose_action = Rc::clone(&window_compose_action);
        let bubble_compose_action = Rc::clone(&bubble_compose_action);

        let master_badge = master_badge.clone();
        let strip_box = strip_box.clone();
        let chat_panel = chat_panel.clone();
        let bubble_header_title = bubble_header_title.clone();
        let bubble_header_sub = bubble_header_sub.clone();
        let bubble_pinned_bar = bubble_pinned_bar.clone();
        let bubble_pinned_lbl = bubble_pinned_lbl.clone();
        let bubble_messages_box = bubble_messages_box.clone();
        let bubble_scroll = bubble_scroll.clone();
        let bubble_window = bubble_window.clone();
        let bubble_compose_banner = bubble_compose_banner.clone();
        let bubble_compose_title = bubble_compose_title.clone();
        let bubble_compose_sub = bubble_compose_sub.clone();
        let bubble_entry = bubble_entry.clone();

        let service_buttons_box = service_buttons_box.clone();
        let contacts_col_title = contacts_col_title.clone();
        let btn_quick_sync_tg = btn_quick_sync_tg.clone();
        let btn_tab_direct = btn_tab_direct.clone();
        let btn_tab_groups = btn_tab_groups.clone();
        let btn_tab_muted = btn_tab_muted.clone();
        let contacts_list_box = contacts_list_box.clone();
        let win_header_avatar_box = win_header_avatar_box.clone();
        let win_chat_title = win_chat_title.clone();
        let win_chat_sub = win_chat_sub.clone();
        let win_pinned_bar = win_pinned_bar.clone();
        let win_pinned_preview = win_pinned_preview.clone();
        let btn_call_header = btn_call.clone();
        let btn_chat_more = btn_chat_more.clone();
        let win_messages_box = win_messages_box.clone();
        let win_messages_scroll = win_messages_scroll.clone();
        let win_compose_banner = win_compose_banner.clone();
        let win_compose_title = win_compose_title.clone();
        let win_compose_sub = win_compose_sub.clone();
        let win_entry = win_entry.clone();
        let win_search_count = win_search_count.clone();
        let win_search_entry = win_search_entry.clone();
        let window_chat_search = Rc::clone(&window_chat_search);
        let remote_search = Rc::clone(&remote_search);
        let history_context = Rc::clone(&history_context);
        let pinned_cycle = Rc::clone(&pinned_cycle);
        let right_stack = right_stack.clone();
        let recalculate_layout = Rc::clone(&recalculate_layout);

        REFRESH_UI.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move || {
            *is_rebuilding_ui.borrow_mut() = true;
            let prev_win_scroll = win_messages_scroll.vadjustment().value();
            let prev_win_max = (win_messages_scroll.vadjustment().upper()
                - win_messages_scroll.vadjustment().page_size())
            .max(0.0);
            let keep_window_scroll = prev_win_max > 0.0 && (prev_win_max - prev_win_scroll) > 120.0;

            let mut list = sessions.borrow().clone();
            list.sort_by_key(|chat| !chat.pinned);

            // 1. Actualizar contador maestro
            let total_unread: u32 = list
                .iter()
                .filter(|s| s.show_in_floating_bubbles())
                .map(|s| s.unread_count)
                .sum();
            master_badge.set_text(&total_unread.to_string());
            master_badge.set_visible(total_unread > 0);

            // 2. Reconstruir tira de burbujas flotantes
            while let Some(child) = strip_box.first_child() {
                strip_box.remove(&child);
            }

            let current_bubble_id = active_bubble_chat_id.borrow().clone();
            for chat in list.iter().filter(|c| {
                c.show_in_floating_bubbles() || current_bubble_id.as_deref() == Some(c.id.as_str())
            }) {
                let overlay = Overlay::new();
                overlay.set_halign(Align::Start);
                overlay.set_valign(Align::Start);

                let btn = Button::new();
                btn.add_css_class("chat-bubble-btn");
                btn.add_css_class(&chat.avatar_color_class);
                if current_bubble_id.as_deref() == Some(chat.id.as_str()) {
                    btn.add_css_class("chat-bubble-active");
                }
                btn.set_size_request(CHAT_BUBBLE_SIZE, CHAT_BUBBLE_SIZE);
                btn.set_tooltip_text(Some(&format!(
                    "{} ({})",
                    chat.contact_name, chat.service_name
                )));

                let av_widget = build_avatar_widget(
                    &chat.initials,
                    &chat.avatar_color_class,
                    chat.avatar_path.as_deref(),
                    CHAT_BUBBLE_SIZE - 4,
                );
                btn.set_child(Some(&av_widget));

                // Acciones del chat también en Modo Burbuja (clic derecho).
                let bubble_chat_popover = build_chat_management_popover(
                    &chat.id,
                    chat.archived,
                    chat.muted,
                    chat.unread_count > 0,
                    chat.pinned,
                    &sessions,
                    &active_window_chat_id,
                    &active_bubble_chat_id,
                    &tg_cmd_tx,
                    &sg_cmd_tx,
                );
                bubble_chat_popover.set_parent(&btn);
                bubble_chat_popover.set_has_arrow(true);
                let bubble_rclick = GestureClick::builder().button(3).build();
                bubble_rclick.set_propagation_phase(gtk4::PropagationPhase::Capture);
                bubble_rclick.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                    let rect = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                    bubble_chat_popover.set_pointing_to(Some(&rect));
                    bubble_chat_popover.set_position(gtk4::PositionType::Bottom);
                    bubble_chat_popover.popup();
                });
                btn.add_controller(bubble_rclick);

                let badge_svc = Label::new(Some(&chat.service_badge));
                badge_svc.add_css_class("badge-service");
                badge_svc.add_css_class(&chat.service_css_class);
                badge_svc.set_halign(Align::End);
                badge_svc.set_valign(Align::End);

                let badge_unread = Label::new(Some(&chat.unread_count.to_string()));
                badge_unread.add_css_class("badge-unread");
                badge_unread.set_halign(Align::End);
                badge_unread.set_valign(Align::Start);
                badge_unread.set_visible(chat.unread_count > 0);

                overlay.set_child(Some(&btn));
                overlay.add_overlay(&badge_svc);
                overlay.add_overlay(&badge_unread);

                let cid = chat.id.clone();
                let sessions_ref = Rc::clone(&sessions);
                let active_bubble_ref = Rc::clone(&active_bubble_chat_id);
                let tg_cmd_tx_ref = tg_cmd_tx.clone();
                let sg_cmd_tx_ref = sg_cmd_tx.clone();
                let bubble_scroll_ref = bubble_scroll.clone();
                let bubble_box_ref = bubble_messages_box.clone();
                let bubble_anchor_ref = Rc::clone(&bubble_unread_anchor);

                btn.connect_clicked(move |_| {
                    let is_same = active_bubble_ref.borrow().as_deref() == Some(cid.as_str());
                    if is_same {
                        *active_bubble_ref.borrow_mut() = None;
                        trigger_refresh();
                    } else {
                        *active_bubble_ref.borrow_mut() = Some(cid.clone());
                        let mut need_history = false;
                        let mut need_sg_history = false;
                        let mut read_max = 0;
                        if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid)
                        {
                            read_max = s.read_inbox_max_id;
                            s.unread_divider_max_id =
                                if s.unread_count > 0 && s.read_inbox_max_id > 0 {
                                    Some(s.read_inbox_max_id)
                                } else {
                                    None
                                };
                            s.forced_unread = false;
                            s.unread_count = 0;
                            if s.id.starts_with("tg_") && !s.history_loaded {
                                s.history_loaded = true;
                                need_history = true;
                            }
                            if s.id.starts_with("sg_") && !s.history_loaded {
                                s.history_loaded = true;
                                need_sg_history = true;
                            }
                        }
                        if need_history {
                            let _ = tg_cmd_tx_ref.send(TelegramCommand::LoadHistory {
                                chat_id: cid.clone(),
                                read_inbox_max_id: read_max,
                            });
                        }
                        if need_sg_history {
                            let _ = sg_cmd_tx_ref.send(SignalCommand::LoadHistory {
                                chat_id: cid.clone(),
                                limit: 20,
                            });
                        }
                        if !need_history && cid.starts_with("tg_") {
                            let _ = tg_cmd_tx_ref.send(TelegramCommand::MarkAsRead {
                                chat_id: cid.clone(),
                            });
                        }
                        if !need_sg_history && cid.starts_with("sg_") {
                            let _ = sg_cmd_tx_ref.send(SignalCommand::MarkRead {
                                chat_id: cid.clone(),
                            });
                        }
                        trigger_refresh();
                        let anchor = bubble_anchor_ref.borrow().clone();
                        scroll_to_unread_or_bottom_later(
                            &bubble_scroll_ref,
                            &bubble_box_ref,
                            anchor,
                        );
                    }
                });

                strip_box.append(&overlay);
            }

            // 3. Actualizar panel de chat flotante (Modo Burbuja)
            let is_exp = *expanded.borrow();
            strip_box.set_visible(is_exp);

            if let Some(active_id) = active_bubble_chat_id.borrow().clone() {
                if let Some(chat) = list.iter().find(|c| c.id == active_id && !c.dismissed) {
                    bubble_header_title.set_text(&chat.contact_name);
                    let bubble_sub = match chat.category {
                        ChatCategory::Direct => format_presence(chat.presence),
                        ChatCategory::GroupOrChannel => "Grupo / Canal".to_string(),
                    };
                    bubble_header_sub.set_text(&bubble_sub);

                    if let Some((_pinned_id, preview)) =
                        current_pinned(chat, &pinned_cycle.borrow())
                    {
                        let total = chat.pinned_messages.len();
                        let suffix = if total > 1 {
                            let index =
                                *pinned_cycle.borrow().get(&chat.id).unwrap_or(&0) % total + 1;
                            format!(" · {index}/{total}")
                        } else {
                            String::new()
                        };
                        bubble_pinned_lbl.set_text(&format!("📌 {preview}{suffix}"));
                        bubble_pinned_bar.set_visible(true);
                    } else {
                        bubble_pinned_bar.set_visible(false);
                    }
                    let in_context =
                        history_context.borrow().as_deref() == Some(chat.id.as_str());
                    btn_bubble_jump_bottom.set_label(if in_context { "↩" } else { "↓" });
                    btn_bubble_jump_bottom.set_tooltip_text(Some(if in_context {
                        "Volver a mensajes recientes"
                    } else {
                        "Ir al final del chat y marcar como leído"
                    }));

                    {
                        let cfg = config.borrow();
                        chat_panel.set_size_request(cfg.panel_w, cfg.panel_h);
                    }

                    let anchor = populate_messages_container(
                        &bubble_messages_box,
                        &chat.id,
                        &chat.messages,
                        chat.unread_divider_max_id,
                        chat.read_outbox_max_id,
                        true,
                        &sessions,
                        &bubble_compose_action,
                        &bubble_entry,
                        &tg_cmd_tx,
                        &sg_cmd_tx,
                        None,
                    );
                    *bubble_unread_anchor.borrow_mut() = anchor;

                    if chat.messages.is_empty() {
                        let empty = Label::new(Some("Sin mensajes todavía"));
                        empty.add_css_class("empty-state-sub");
                        empty.set_halign(Align::Center);
                        empty.set_margin_top(12);
                        bubble_messages_box.append(&empty);
                    }

                    update_compose_banner_ui(
                        &chat.id,
                        &bubble_compose_action,
                        &bubble_compose_banner,
                        &bubble_compose_title,
                        &bubble_compose_sub,
                    );

                    chat_panel.set_visible(is_exp);
                    bubble_window.set_keyboard_mode(if is_exp {
                        KeyboardMode::OnDemand
                    } else {
                        KeyboardMode::None
                    });
                } else {
                    chat_panel.set_visible(false);
                    bubble_window.set_keyboard_mode(KeyboardMode::None);
                }
            } else {
                chat_panel.set_visible(false);
                bubble_window.set_keyboard_mode(KeyboardMode::None);
            }

            recalculate_layout();

            // 4. Actualizar barra lateral de servicios (Columna 1)
            while let Some(child) = service_buttons_box.first_child() {
                service_buttons_box.remove(&child);
            }

            // 4a. Estado de cada panel de acceso, independiente por servicio.
            for (kind, panel) in auth_panels.iter() {
                let state = accounts.borrow().state(*kind);
                let (status, css) = match state {
                    AccountState::Connected => ("Conectado", "status-pill-ok"),
                    AccountState::LoggingIn => ("Conectando...", "status-pill-warn"),
                    AccountState::AwaitingQr => ("Esperando QR", "status-pill-warn"),
                    AccountState::Awaiting2fa => ("Verificación 2FA", "status-pill-warn"),
                    AccountState::Error => ("Error", "status-pill-error"),
                    AccountState::LoggedOut => ("Sin conectar", "status-pill-warn"),
                };
                paint_status_badge(&panel.status_badge, status, css);
                let action = match state {
                    AccountState::Connected => "Abrir chats",
                    AccountState::LoggingIn => "Conectando...",
                    AccountState::AwaitingQr => "Generar otro QR",
                    AccountState::Awaiting2fa => "Verificar 2FA",
                    AccountState::Error => "Reintentar",
                    AccountState::LoggedOut => "Iniciar sesión",
                };
                panel.action_btn.set_label(action);
                panel
                    .action_btn
                    .set_sensitive(!matches!(state, AccountState::LoggingIn));
                let visible_logout = accounts.borrow().remembered(*kind)
                    || matches!(state, AccountState::Connected);
                panel.logout_btn.set_visible(visible_logout);
                panel.logout_btn.set_sensitive(visible_logout);
                if matches!(state, AccountState::Connected | AccountState::LoggedOut) {
                    panel.qr_frame.set_visible(false);
                }
            }

            // 4b. Columna 1: solo «Todo» y servicios con sesión iniciada.
            normalize_service_filter(&accounts.borrow(), &active_service_filter);
            let filters = allowed_service_filters(&accounts.borrow());

            let current_filter = active_service_filter.borrow().clone();
            for (filter_key, kind) in filters {
                let ov = Overlay::new();
                ov.set_halign(Align::Center);

                let fbtn = Button::new();
                let icon = match kind {
                    Some(k) => brand_icon_image(k, 24),
                    None => silfo_symbol_image(24),
                };
                if let Some(image) = icon {
                    fbtn.set_child(Some(&image));
                }
                fbtn.set_tooltip_text(Some(match filter_key {
                    "ALL" => "Todos los servicios",
                    "WhatsApp Business" => "WhatsApp Business",
                    other => other,
                }));
                fbtn.add_css_class("service-filter-btn");
                if current_filter == filter_key {
                    fbtn.add_css_class("service-filter-active");
                }

                let unread_for_service: u32 = list
                    .iter()
                    .filter(|c| {
                        (filter_key == "ALL" || c.service_name == filter_key)
                            && !c.is_muted_or_archived()
                    })
                    .map(|c| c.unread_count)
                    .sum();

                let badge = Label::new(Some(&unread_for_service.to_string()));
                badge.add_css_class("badge-unread");
                badge.set_halign(Align::End);
                badge.set_valign(Align::Start);
                badge.set_visible(unread_for_service > 0);

                ov.set_child(Some(&fbtn));
                ov.add_overlay(&badge);

                let fk = filter_key.to_string();
                let filter_ref = Rc::clone(&active_service_filter);
                let right_stack_ref = right_stack.downgrade();
                let app_stack_ref = app_stack.downgrade();
                fbtn.connect_clicked(move |_| {
                    *filter_ref.borrow_mut() = fk.clone();
                    if let Some(stack) = right_stack_ref.upgrade() {
                        stack.set_visible_child_name("chat");
                    }
                    if let Some(stack) = app_stack_ref.upgrade() {
                        stack.set_visible_child_name("chats");
                    }
                    trigger_refresh();
                });

                service_buttons_box.append(&ov);
            }

            // 5. Actualizar pestañas y lista de contactos (Columna 2)
            let is_tg_ok = *tg_connected.borrow();
            let header_text = if current_filter == "ALL" {
                "Todos los servicios".to_string()
            } else if current_filter == "Telegram" {
                if is_tg_ok {
                    "Telegram · Conectado".to_string()
                } else {
                    "Telegram · Demo".to_string()
                }
            } else if current_filter == "Signal" {
                if accounts
                    .borrow()
                    .state(BackendKind::Signal)
                    .is_connected()
                {
                    "Signal · Conectado".to_string()
                } else {
                    "Signal · Sin sesión".to_string()
                }
            } else {
                current_filter.clone()
            };
            contacts_col_title.set_text(&header_text);
            btn_quick_sync_tg.set_visible(!is_tg_ok);

            let count_direct = list
                .iter()
                .filter(|c| {
                    (current_filter == "ALL" || c.service_name == current_filter)
                        && c.matches_tab(CenterTab::Direct)
                })
                .count();
            let count_groups = list
                .iter()
                .filter(|c| {
                    (current_filter == "ALL" || c.service_name == current_filter)
                        && c.matches_tab(CenterTab::Groups)
                })
                .count();
            let count_muted = list
                .iter()
                .filter(|c| {
                    (current_filter == "ALL" || c.service_name == current_filter)
                        && c.matches_tab(CenterTab::MutedAndArchived)
                })
                .count();

            btn_tab_direct.set_label(&format!("💬 Privados ({})", count_direct));
            btn_tab_groups.set_label(&format!("👥 Grupos ({})", count_groups));
            btn_tab_muted.set_label(&format!("🔇 Silenciados ({})", count_muted));

            let current_tab = *active_center_tab.borrow();
            if current_tab == CenterTab::Direct {
                btn_tab_direct.add_css_class("category-tab-active");
            } else {
                btn_tab_direct.remove_css_class("category-tab-active");
            }
            if current_tab == CenterTab::Groups {
                btn_tab_groups.add_css_class("category-tab-active");
            } else {
                btn_tab_groups.remove_css_class("category-tab-active");
            }
            if current_tab == CenterTab::MutedAndArchived {
                btn_tab_muted.add_css_class("category-tab-active");
            } else {
                btn_tab_muted.remove_css_class("category-tab-active");
            }

            while let Some(child) = contacts_list_box.first_child() {
                contacts_list_box.remove(&child);
            }

            let q = search_query.borrow().to_lowercase();
            let current_win_chat = active_window_chat_id.borrow().clone();

            for chat in list.iter() {
                if current_filter != "ALL" && chat.service_name != current_filter {
                    continue;
                }
                if q.is_empty() && !chat.matches_tab(current_tab) {
                    continue;
                }
                if !q.is_empty() {
                    let match_name = chat.contact_name.to_lowercase().contains(&q);
                    let match_msg = chat
                        .messages
                        .iter()
                        .any(|m| m.preview_text.to_lowercase().contains(&q));
                    if !match_name && !match_msg {
                        continue;
                    }
                }

                let card_row_box = GtkBox::new(Orientation::Horizontal, 4);
                card_row_box.add_css_class("contact-card");
                card_row_box.set_overflow(Overflow::Hidden);
                card_row_box.set_hexpand(true);
                if current_win_chat.as_deref() == Some(chat.id.as_str()) {
                    card_row_box.add_css_class("contact-card-active");
                }

                let card_btn = Button::new();
                card_btn.add_css_class("contact-card");
                card_btn.set_hexpand(true);
                card_btn.set_overflow(Overflow::Hidden);

                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.set_valign(Align::Center);

                let av_overlay = Overlay::new();
                av_overlay.set_valign(Align::Center);
                let av_widget = build_avatar_widget(
                    &chat.initials,
                    &chat.avatar_color_class,
                    chat.avatar_path.as_deref(),
                    44,
                );

                let svc_mini = Label::new(Some(&chat.service_badge));
                svc_mini.add_css_class("badge-service");
                svc_mini.set_halign(Align::End);
                svc_mini.set_valign(Align::End);

                av_overlay.set_child(Some(&av_widget));
                av_overlay.add_overlay(&svc_mini);

                let mid_col = GtkBox::new(Orientation::Vertical, 3);
                mid_col.set_hexpand(true);
                mid_col.set_valign(Align::Center);

                let top_line = GtkBox::new(Orientation::Horizontal, 6);
                top_line.set_hexpand(true);
                let prefix_icon = if chat.category == ChatCategory::GroupOrChannel {
                    "📢 "
                } else {
                    ""
                };
                let name_lbl = Label::new(Some(&format!("{}{}", prefix_icon, chat.contact_name)));
                name_lbl.add_css_class("chat-header-title");
                name_lbl.set_halign(Align::Start);
                name_lbl.set_hexpand(true);
                name_lbl.set_single_line_mode(true);
                name_lbl.set_width_chars(1);
                name_lbl.set_max_width_chars(if chat.pinned { 22 } else { 26 });
                name_lbl.set_ellipsize(EllipsizeMode::End);

                let time_txt = chat
                    .messages
                    .last()
                    .map(|m| short_list_time(&m.time))
                    .unwrap_or_default();
                let time_lbl = Label::new(Some(&time_txt));
                time_lbl.add_css_class("chat-header-sub");
                time_lbl.set_halign(Align::End);

                top_line.append(&name_lbl);
                top_line.append(&time_lbl);

                let bottom_line = GtkBox::new(Orientation::Horizontal, 6);
                let (sender_prefix, msg_body) = if let Some(last_m) = chat.messages.last() {
                    let clean_body = single_line_preview(&last_m.preview_text);
                    if last_m.outgoing {
                        let check_prefix = if last_m.id.is_zero() {
                            "🕒 Tú: "
                        } else if last_m.id.as_i64() <= chat.read_outbox_max_id {
                            "✓✓ Tú: "
                        } else {
                            "✓ Tú: "
                        };
                        (check_prefix.to_string(), clean_body)
                    } else if chat.category == ChatCategory::GroupOrChannel {
                        (
                            format!("{}: ", single_line_preview(&last_m.sender)),
                            clean_body,
                        )
                    } else {
                        (String::new(), clean_body)
                    }
                } else {
                    (String::new(), "Sin mensajes recientes".to_string())
                };

                if !sender_prefix.is_empty() {
                    let sender_lbl = Label::new(Some(&sender_prefix));
                    sender_lbl.add_css_class("preview-sender");
                    sender_lbl.set_single_line_mode(true);
                    bottom_line.append(&sender_lbl);
                }

                let prev_lbl = Label::new(Some(&msg_body));
                prev_lbl.add_css_class("chat-header-sub");
                if msg_body.starts_with("🎙️")
                    || msg_body.starts_with("📷")
                    || msg_body.starts_with("🎞️")
                    || msg_body.starts_with("🎵")
                    || msg_body.starts_with("📎")
                    || msg_body.starts_with("✨")
                {
                    prev_lbl.add_css_class("preview-media");
                }
                prev_lbl.set_halign(Align::Start);
                prev_lbl.set_hexpand(true);
                prev_lbl.set_single_line_mode(true);
                prev_lbl.set_width_chars(1);
                prev_lbl.set_ellipsize(EllipsizeMode::End);
                bottom_line.append(&prev_lbl);

                if chat.unread_count > 0 {
                    let unread_lbl = Label::new(Some(&chat.unread_count.to_string()));
                    if chat.is_muted_or_archived() {
                        unread_lbl.add_css_class("badge-unread-muted");
                    } else {
                        unread_lbl.add_css_class("badge-unread");
                    }
                    unread_lbl.set_halign(Align::End);
                    bottom_line.append(&unread_lbl);
                }
                if chat.pinned {
                    let pin_lbl = Label::new(Some("📌"));
                    pin_lbl.add_css_class("chat-pin-indicator");
                    pin_lbl.set_halign(Align::End);
                    pin_lbl.set_tooltip_text(Some("Chat fijado"));
                    bottom_line.append(&pin_lbl);
                }

                mid_col.append(&top_line);
                mid_col.append(&bottom_line);

                row.append(&av_overlay);
                row.append(&mid_col);
                card_btn.set_child(Some(&row));

                // Menú contextual de gestión del chat: toda la tarjeta responde a clic derecho.
                let chat_popover = build_chat_management_popover(
                    &chat.id,
                    chat.archived,
                    chat.muted,
                    chat.unread_count > 0,
                    chat.pinned,
                    &sessions,
                    &active_window_chat_id,
                    &active_bubble_chat_id,
                    &tg_cmd_tx,
                    &sg_cmd_tx,
                );

                // Clic derecho en cualquier parte de la tarjeta abre el menú del chat.
                // El popover se emparenta para que GTK no lo destruya al salir de ámbito.
                chat_popover.set_parent(&card_row_box);
                chat_popover.set_has_arrow(true);
                let rclick = GestureClick::builder().button(3).build();
                rclick.set_propagation_phase(gtk4::PropagationPhase::Capture);
                rclick.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                    let rect = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                    chat_popover.set_pointing_to(Some(&rect));
                    chat_popover.set_position(gtk4::PositionType::Bottom);
                    chat_popover.popup();
                });
                card_row_box.add_controller(rclick);

                let cid = chat.id.clone();
                let needs_avatar = chat.avatar_path.is_none();
                let win_chat_ref = Rc::clone(&active_window_chat_id);
                let sessions_ref = Rc::clone(&sessions);
                let right_stack_ref = right_stack.downgrade();
                let tg_cmd_tx_ref = tg_cmd_tx.clone();
                let sg_cmd_tx_ref = sg_cmd_tx.clone();
                let win_search_entry_ref = win_search_entry.clone();
                let win_scroll_ref = win_messages_scroll.clone();
                let win_box_ref = win_messages_box.clone();
                let win_anchor_ref = Rc::clone(&win_unread_anchor);

                card_btn.connect_clicked(move |_| {
                    *win_chat_ref.borrow_mut() = Some(cid.clone());
                    win_search_entry_ref.set_text("");
                    if needs_avatar && cid.starts_with("tg_") {
                        let _ = tg_cmd_tx_ref.send(TelegramCommand::EnsureAvatar {
                            chat_id: cid.clone(),
                        });
                    }
                    if let Some(stack) = right_stack_ref.upgrade() {
                        stack.set_visible_child_name("chat");
                    }
                    let mut need_history = false;
                    let mut need_sg_history = false;
                    let mut read_max = 0;
                    if let Some(s) = sessions_ref.borrow_mut().iter_mut().find(|s| s.id == cid) {
                        read_max = s.read_inbox_max_id;
                        s.unread_divider_max_id = if s.unread_count > 0 && s.read_inbox_max_id > 0 {
                            Some(s.read_inbox_max_id)
                        } else {
                            None
                        };
                        s.forced_unread = false;
                        s.unread_count = 0;
                        if s.id.starts_with("tg_") && !s.history_loaded {
                            s.history_loaded = true;
                            need_history = true;
                        }
                        if s.id.starts_with("sg_") && !s.history_loaded {
                            s.history_loaded = true;
                            need_sg_history = true;
                        }
                    }
                    if need_history {
                        let _ = tg_cmd_tx_ref.send(TelegramCommand::LoadHistory {
                            chat_id: cid.clone(),
                            read_inbox_max_id: read_max,
                        });
                    }
                    if need_sg_history {
                        let _ = sg_cmd_tx_ref.send(SignalCommand::LoadHistory {
                            chat_id: cid.clone(),
                            limit: 20,
                        });
                    }
                    if !need_history && cid.starts_with("tg_") {
                        let _ = tg_cmd_tx_ref.send(TelegramCommand::MarkAsRead {
                            chat_id: cid.clone(),
                        });
                    }
                    if !need_sg_history && cid.starts_with("sg_") {
                        let _ = sg_cmd_tx_ref.send(SignalCommand::MarkRead {
                            chat_id: cid.clone(),
                        });
                    }
                    trigger_refresh();
                    let anchor = win_anchor_ref.borrow().clone();
                    scroll_to_unread_or_bottom_later(&win_scroll_ref, &win_box_ref, anchor);
                });

                card_row_box.append(&card_btn);
                contacts_list_box.append(&card_row_box);
            }

            if contacts_list_box.first_child().is_none() {
                let empty = GtkBox::new(Orientation::Vertical, 8);
                empty.add_css_class("empty-state");
                let (icon, title, sub) = if !q.is_empty() {
                    (
                        "🔍",
                        "Sin resultados",
                        "Prueba con otro texto o cambia el filtro de servicio.",
                    )
                } else {
                    (
                        "💬",
                        "No hay chats aquí",
                        "Vincula Telegram con el código QR para sincronizar tus conversaciones.",
                    )
                };
                let empty_icon = Label::new(Some(icon));
                empty_icon.add_css_class("empty-state-icon");
                let empty_title = Label::new(Some(title));
                empty_title.add_css_class("empty-state-title");
                let empty_sub = Label::new(Some(sub));
                empty_sub.add_css_class("empty-state-sub");
                empty_sub.set_wrap(true);
                empty.append(&empty_icon);
                empty.append(&empty_title);
                empty.append(&empty_sub);
                contacts_list_box.append(&empty);
            }

            // 6. Actualizar conversación activa (Columna 3)
            if let Some(win_cid) = active_window_chat_id.borrow().clone() {
                if let Some(chat) = list.iter().find(|c| c.id == win_cid) {
                    while let Some(child) = win_header_avatar_box.first_child() {
                        win_header_avatar_box.remove(&child);
                    }
                    let header_av = build_avatar_widget(
                        &chat.initials,
                        &chat.avatar_color_class,
                        chat.avatar_path.as_deref(),
                        36,
                    );
                    win_header_avatar_box.append(&header_av);

                    win_chat_title.set_text(&chat.contact_name);
                    let subtitle = match chat.category {
                        ChatCategory::Direct => format_presence(chat.presence),
                        ChatCategory::GroupOrChannel => "Grupo / Canal".to_string(),
                    };
                    win_chat_sub.set_text(&subtitle);

                    if let Some((pinned_id, preview)) =
                        current_pinned(chat, &pinned_cycle.borrow())
                    {
                        let sender = chat
                            .messages
                            .iter()
                            .find(|message| message.id == pinned_id)
                            .map(|message| message.sender.clone());
                        let total = chat.pinned_messages.len();
                        let suffix = if total > 1 {
                            let index =
                                *pinned_cycle.borrow().get(&chat.id).unwrap_or(&0) % total + 1;
                            format!(" · {index}/{total}")
                        } else {
                            String::new()
                        };
                        let body = if let Some(sender) = sender {
                            format!("{sender}: {preview}{suffix}")
                        } else {
                            format!("{preview}{suffix}")
                        };
                        win_pinned_preview.set_text(&body);
                        win_pinned_bar.set_visible(true);
                    } else {
                        win_pinned_bar.set_visible(false);
                    }
                    let in_context =
                        history_context.borrow().as_deref() == Some(chat.id.as_str());
                    btn_win_jump_bottom.set_label(if in_context { "↩" } else { "↓" });
                    btn_win_jump_bottom.set_tooltip_text(Some(if in_context {
                        "Volver a mensajes recientes"
                    } else {
                        "Ir al final del chat y marcar como leído"
                    }));

                    // Llamadas y videollamadas quedan como capacidad futura: si el
                    // motor no las soporta, los botones no se muestran.
                    let caps = backends::kind_from_chat_id(&chat.id)
                        .map(backends::capabilities)
                        .unwrap_or(backends::capabilities(BackendKind::Telegram));
                    btn_call_header.set_visible(caps.calls);

                    let header_popover = build_chat_management_popover(
                        &chat.id,
                        chat.archived,
                        chat.muted,
                        chat.unread_count > 0,
                        chat.pinned,
                        &sessions,
                        &active_window_chat_id,
                        &active_bubble_chat_id,
                        &tg_cmd_tx,
                        &sg_cmd_tx,
                    );
                    btn_chat_more.set_popover(Some(&header_popover));

                    let chat_query = window_chat_search.borrow().to_lowercase();
                    let (search_loading, search_error, remote_results) = {
                        let state = remote_search.borrow();
                        if !chat_query.is_empty()
                            && state.query == chat_query
                            && state.chat_id.as_deref() == Some(chat.id.as_str())
                        {
                            (
                                state.loading,
                                state.error.clone(),
                                state.results.clone(),
                            )
                        } else {
                            (false, None, Vec::new())
                        }
                    };
                    let visible_messages: Vec<MockMessage> = if chat_query.is_empty() {
                        chat.messages.clone()
                    } else {
                        // Resultados locales (respuesta inmediata) + remotos, sin
                        // duplicar los mensajes que ya estaban en memoria.
                        let mut merged: Vec<MockMessage> = chat
                            .messages
                            .iter()
                            .filter(|message| {
                                message.text.to_lowercase().contains(&chat_query)
                                    || message.sender.to_lowercase().contains(&chat_query)
                                    || message.preview_text.to_lowercase().contains(&chat_query)
                            })
                            .cloned()
                            .collect();
                        for message in remote_results {
                            if !merged.iter().any(|known| known.id == message.id) {
                                merged.push(message);
                            }
                        }
                        merged.sort_by(|a, b| a.id.cmp(&b.id));
                        merged
                    };
                    if chat_query.is_empty() {
                        win_search_count.set_text("");
                    } else if let Some(error) = search_error {
                        win_search_count.set_text(&format!("⚠ {error}"));
                    } else if search_loading && visible_messages.is_empty() {
                        win_search_count.set_text("Buscando en el historial…");
                    } else {
                        win_search_count
                            .set_text(&format!("{} resultado(s)", visible_messages.len()));
                    }

                    let on_message_click: Option<Rc<dyn Fn(MessageId)>> =
                        if chat_query.is_empty() {
                            None
                        } else {
                            let cid = chat.id.clone();
                            let tg_jump = tg_cmd_tx.clone();
                            let query = Rc::clone(&window_chat_search);
                            let entry = win_search_entry.clone();
                            let remote = Rc::clone(&remote_search);
                            Some(Rc::new(move |mid: MessageId| {
                                if cid.starts_with("tg_") {
                                    let _ = tg_jump.send(TelegramCommand::LoadMessageContext {
                                        chat_id: cid.clone(),
                                        msg_id: mid,
                                    });
                                }
                                query.borrow_mut().clear();
                                entry.set_text("");
                                *remote.borrow_mut() = RemoteSearchState::default();
                            }))
                        };
                    let anchor = populate_messages_container(
                        &win_messages_box,
                        &chat.id,
                        &visible_messages,
                        chat.unread_divider_max_id,
                        chat.read_outbox_max_id,
                        false,
                        &sessions,
                        &window_compose_action,
                        &win_entry,
                        &tg_cmd_tx,
                        &sg_cmd_tx,
                        on_message_click,
                    );
                    *win_unread_anchor.borrow_mut() = anchor;

                    if keep_window_scroll {
                        let scroll_ref = win_messages_scroll.clone();
                        let target = prev_win_scroll;
                        glib::idle_add_local_once(move || {
                            scroll_ref.vadjustment().set_value(target);
                        });
                    }

                    // Un chat sin mensajes (habitual en Signal tras vincular el
                    // dispositivo) no debe verse como un panel en blanco.
                    if chat.messages.is_empty() || (!chat_query.is_empty() && visible_messages.is_empty()) {
                        let searching = !chat_query.is_empty();
                        let empty = GtkBox::new(Orientation::Vertical, 8);
                        empty.add_css_class("empty-state");
                        empty.set_valign(Align::Center);
                        empty.set_halign(Align::Center);
                        let empty_icon = Label::new(Some(if searching { "🔍" } else { "💬" }));
                        empty_icon.add_css_class("empty-state-icon");
                        let empty_title = Label::new(Some(if searching {
                            "Sin resultados"
                        } else {
                            "Sin mensajes todavía"
                        }));
                        empty_title.add_css_class("empty-state-title");
                        let sub_text = if searching {
                            "Prueba con otro texto dentro de esta conversación."
                        } else if chat.service_name == "Signal" {
                            "Signal no entrega el historial anterior a la vinculación. Los mensajes nuevos aparecerán aquí."
                        } else {
                            "Los mensajes nuevos aparecerán aquí."
                        };
                        let empty_sub = Label::new(Some(sub_text));
                        empty_sub.add_css_class("empty-state-sub");
                        empty_sub.set_wrap(true);
                        empty_sub.set_justify(Justification::Center);
                        empty.append(&empty_icon);
                        empty.append(&empty_title);
                        empty.append(&empty_sub);
                        win_messages_box.append(&empty);
                    }

                    update_compose_banner_ui(
                        &chat.id,
                        &window_compose_action,
                        &win_compose_banner,
                        &win_compose_title,
                        &win_compose_sub,
                    );
                } else {
                    while let Some(child) = win_messages_box.first_child() {
                        win_messages_box.remove(&child);
                    }
                    let empty = GtkBox::new(Orientation::Vertical, 8);
                    empty.add_css_class("empty-state");
                    empty.set_valign(Align::Center);
                    empty.set_halign(Align::Center);
                    let empty_icon = Label::new(Some("✈️"));
                    empty_icon.add_css_class("empty-state-icon");
                    let empty_title = Label::new(Some("Selecciona una conversación"));
                    empty_title.add_css_class("empty-state-title");
                    let empty_sub = Label::new(Some(
                        "Los mensajes aparecerán aquí al abrir un chat o al sincronizar Telegram.",
                    ));
                    empty_sub.add_css_class("empty-state-sub");
                    empty_sub.set_wrap(true);
                    empty.append(&empty_icon);
                    empty.append(&empty_title);
                    empty.append(&empty_sub);
                    win_messages_box.append(&empty);
                }
            }

            // El ancho vive en `config.contacts_col_w` y se aplica al crear el
            // `Paned`. Un refresco no debe reescribirlo: hacerlo convertía cada
            // sincronización en una "reparación" que deformaba Silenciados.
            *is_rebuilding_ui.borrow_mut() = false;
            }));
        });
    }

    // Botones para cancelar respuesta / edición
    {
        let window_compose_action = Rc::clone(&window_compose_action);
        let win_entry = win_entry.clone();
        btn_cancel_win_compose.connect_clicked(move |_| {
            let was_edit = matches!(
                *window_compose_action.borrow(),
                Some(ComposeAction::Edit { .. })
            );
            *window_compose_action.borrow_mut() = None;
            if was_edit {
                win_entry.set_text("");
            }
            trigger_refresh();
        });
    }
    {
        let bubble_compose_action = Rc::clone(&bubble_compose_action);
        let bubble_entry = bubble_entry.clone();
        btn_cancel_bubble_compose.connect_clicked(move |_| {
            let was_edit = matches!(
                *bubble_compose_action.borrow(),
                Some(ComposeAction::Edit { .. })
            );
            *bubble_compose_action.borrow_mut() = None;
            if was_edit {
                bubble_entry.set_text("");
            }
            trigger_refresh();
        });
    }

    // Conexión de las 3 pestañas superiores
    {
        let active_center_tab = Rc::clone(&active_center_tab);
        let sessions = Rc::clone(&sessions);
        let active_window = Rc::clone(&active_window_chat_id);
        let right_stack = right_stack.clone();
        let service_filter = Rc::clone(&active_service_filter);
        let search_query = Rc::clone(&search_query);
        let tab = CenterTab::Direct;
        btn_tab_direct.connect_clicked(move |_| {
            *active_center_tab.borrow_mut() = tab;
            let filter_value = service_filter.borrow().clone();
            let query_value = search_query.borrow().to_lowercase();
            resolve_tab_selection(
                &sessions,
                &active_window,
                &right_stack,
                tab,
                &filter_value,
                &query_value,
            );
            trigger_refresh();
        });
    }
    {
        let active_center_tab = Rc::clone(&active_center_tab);
        let sessions = Rc::clone(&sessions);
        let active_window = Rc::clone(&active_window_chat_id);
        let right_stack = right_stack.clone();
        let service_filter = Rc::clone(&active_service_filter);
        let search_query = Rc::clone(&search_query);
        let tab = CenterTab::Groups;
        btn_tab_groups.connect_clicked(move |_| {
            *active_center_tab.borrow_mut() = tab;
            let filter_value = service_filter.borrow().clone();
            let query_value = search_query.borrow().to_lowercase();
            resolve_tab_selection(
                &sessions,
                &active_window,
                &right_stack,
                tab,
                &filter_value,
                &query_value,
            );
            trigger_refresh();
        });
    }
    {
        let active_center_tab = Rc::clone(&active_center_tab);
        let sessions = Rc::clone(&sessions);
        let active_window = Rc::clone(&active_window_chat_id);
        let right_stack = right_stack.clone();
        let service_filter = Rc::clone(&active_service_filter);
        let search_query = Rc::clone(&search_query);
        let tab = CenterTab::MutedAndArchived;
        btn_tab_muted.connect_clicked(move |_| {
            *active_center_tab.borrow_mut() = tab;
            let filter_value = service_filter.borrow().clone();
            let query_value = search_query.borrow().to_lowercase();
            resolve_tab_selection(
                &sessions,
                &active_window,
                &right_stack,
                tab,
                &filter_value,
                &query_value,
            );
            trigger_refresh();
        });
    }

    // ========================================================================
    // 4. EVENTOS DEL MOTOR DE TELEGRAM EN TIEMPO REAL (CADA 30ms)
    // ========================================================================
    {
        let sessions = Rc::clone(&sessions);
        let pending_sends = Rc::clone(&pending_sends);
        let tg_connected = Rc::clone(&tg_connected);
        let accounts = Rc::clone(&accounts);
        let auth_panels = Rc::clone(&auth_panels);
        let active_window_chat_id = Rc::clone(&active_window_chat_id);
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let right_stack = right_stack.clone();
        let win_messages_scroll = win_messages_scroll.clone();
        let win_messages_box = win_messages_box.clone();
        let win_unread_anchor = Rc::clone(&win_unread_anchor);
        let bubble_scroll = bubble_scroll.clone();
        let bubble_messages_box = bubble_messages_box.clone();
        let bubble_unread_anchor = Rc::clone(&bubble_unread_anchor);
        let tg_cmd_tx_init = tg_cmd_tx.clone();
        let sg_cmd_tx_init = sg_cmd_tx.clone();
        let at_bottom_events = Rc::clone(&at_bottom);
        let remote_search = Rc::clone(&remote_search);
        let history_context = Rc::clone(&history_context);
        let pending_navigation = Rc::clone(&pending_navigation);

        glib::timeout_add_local(Duration::from_millis(30), move || {
            let mut needs_ui_refresh = false;
            let mut should_scroll_to_target = false;
            let mut should_scroll_bottom = false;

            // El modo contexto pertenece al chat que lo abrió. Al cambiar de
            // conversación se descarta para no mostrar una cronología antigua.
            if let Some(context_chat) = history_context.borrow().clone() {
                let active = active_window_chat_id.borrow().clone();
                let active_bubble = active_bubble_chat_id.borrow().clone();
                if active.as_deref() != Some(context_chat.as_str())
                    && active_bubble.as_deref() != Some(context_chat.as_str())
                {
                    // Al abandonar el modo contexto no debe quedar una ventana
                    // antigua como si fuera el historial reciente del chat.
                    if let Some(chat) = sessions
                        .borrow_mut()
                        .iter_mut()
                        .find(|chat| chat.id == context_chat)
                    {
                        chat.history_loaded = false;
                    }
                    *history_context.borrow_mut() = None;
                }
            }

            while let Ok(ev) = tg_event_rx.try_recv() {
                match ev {
                    // La sesión está autorizada y funcionando.
                    TelegramEvent::Connected { status_text } => {
                        *tg_connected.borrow_mut() = true;
                        accounts.borrow_mut().mark_connected(BackendKind::Telegram);
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(&panel.status_badge, "Conectado", "status-pill-ok");
                            panel.hide_qr();
                        }
                        needs_ui_refresh = true;
                    }

                    // Progreso de conexión, QR o 2FA. No toca la sesión guardada.
                    TelegramEvent::Connecting { status_text } => {
                        *tg_connected.borrow_mut() = false;
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Telegram, AccountState::LoggingIn);
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(
                                &panel.status_badge,
                                "Conectando...",
                                "status-pill-warn",
                            );
                            if let Some(row) = &panel.pass_row {
                                row.set_visible(false);
                            }
                            panel.expires_at.borrow_mut().take();
                        }
                        needs_ui_refresh = true;
                    }

                    // La clave guardada fue revocada: hay que volver a vincular.
                    TelegramEvent::SessionLost { status_text } => {
                        *tg_connected.borrow_mut() = false;
                        {
                            let mut accounts_mut = accounts.borrow_mut();
                            accounts_mut.mark_logged_out(BackendKind::Telegram);
                            accounts_mut.set_state(BackendKind::Telegram, AccountState::Error);
                        }
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&format!("⚠️ {}", status_text));
                            paint_status_badge(
                                &panel.status_badge,
                                "Sesión caducada",
                                "status-pill-error",
                            );
                            panel.hide_qr();
                        }
                        needs_ui_refresh = true;
                    }

                    // Cierre de sesión pedido por el usuario.
                    TelegramEvent::LoggedOut { status_text } => {
                        *tg_connected.borrow_mut() = false;
                        accounts.borrow_mut().mark_logged_out(BackendKind::Telegram);
                        if accounts.borrow().connected_kinds().is_empty() {
                            right_stack.set_visible_child_name("home");
                        }
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(
                                &panel.status_badge,
                                "Sin conectar",
                                "status-pill-warn",
                            );
                            panel.hide_qr();
                        }
                        needs_ui_refresh = true;
                    }

                    // El usuario canceló el QR. La cuenta no se marca como cerrada.
                    TelegramEvent::LoginCancelled { status_text } => {
                        *tg_connected.borrow_mut() = false;
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(
                                &panel.status_badge,
                                "Sin conectar",
                                "status-pill-warn",
                            );
                            panel.hide_qr();
                        }
                        needs_ui_refresh = true;
                    }

                    // Fallo no fatal: se muestra el aviso sin borrar la cuenta ni
                    // sacar al usuario de la conversación que está leyendo.
                    TelegramEvent::OperationError(err) => {
                        let connected = *tg_connected.borrow();
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.feedback_lbl.set_text(&format!("⚠️ {}", err));
                            if !connected {
                                paint_status_badge(
                                    &panel.status_badge,
                                    "Sin conectar",
                                    "status-pill-warn",
                                );
                            }
                        }
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::QrReady {
                        url: _url,
                        svg,
                        valid_for,
                    } => {
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Telegram, AccountState::AwaitingQr);
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            if let Ok(texture) =
                                gdk::Texture::from_bytes(&glib::Bytes::from(svg.as_bytes()))
                            {
                                panel.qr_image.set_paintable(Some(&texture));
                            }
                            *panel.expires_at.borrow_mut() =
                                Some(Instant::now() + Duration::from_secs(valid_for));
                            panel.qr_frame.set_visible(true);
                            panel
                                .feedback_lbl
                                .set_text("Escanea el código con tu app de Telegram.");
                        }
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::QrScanned => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.expires_at.borrow_mut().take();
                            panel
                                .qr_countdown_lbl
                                .set_text("Código escaneado · confirmando acceso...");
                            panel
                                .feedback_lbl
                                .set_text("Código escaneado. Confirmando con Telegram...");
                        }
                    }

                    TelegramEvent::QrCancelled => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.expires_at.borrow_mut().take();
                            panel.qr_frame.set_visible(false);
                        }
                    }

                    TelegramEvent::PasswordRequired => {
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Telegram, AccountState::Awaiting2fa);
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel.expires_at.borrow_mut().take();
                            if let Some(row) = &panel.pass_row {
                                row.set_visible(true);
                            }
                            panel.qr_frame.set_visible(false);
                            panel.feedback_lbl.set_text(
                                "🔐 Tu cuenta pide verificación en dos pasos. Ingresa solo la contraseña 2FA.",
                            );
                        }
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::DialogsLoaded(tg_chats) => {
                        let mut list = sessions.borrow_mut();
                        let forced_unread: HashMap<ChatId, (u32, Option<i64>)> = list
                            .iter()
                            .filter(|c| c.forced_unread)
                            .map(|c| (c.id.clone(), (c.unread_count, c.unread_divider_max_id)))
                            .collect();
                        let pinned: HashMap<ChatId, bool> = list
                            .iter()
                            .filter(|c| c.pinned && !c.id.starts_with("tg_"))
                            .map(|c| (c.id.clone(), true))
                            .collect();
                        list.retain(|c| c.service_name != "Telegram");
                        let preferred = tg_chats
                            .iter()
                            .find(|c| c.matches_tab(CenterTab::Direct))
                            .or_else(|| tg_chats.first())
                            .map(|c| (c.id.clone(), c.read_inbox_max_id));
                        for mut c in tg_chats {
                            if let Some((count, divider)) = forced_unread.get(&c.id) {
                                c.forced_unread = true;
                                c.unread_count = *count;
                                c.unread_divider_max_id = *divider;
                            }
                            if pinned.contains_key(&c.id) {
                                c.pinned = true;
                            }
                            list.push(c);
                        }
                        // La lista de Telegram se ha reconstruido: descarta selecciones
                        // de burbuja que ya no corresponden a ningún chat.
                        {
                            let active_bub = active_bubble_chat_id.borrow();
                            if let Some(cid) = active_bub.as_deref()
                                && !list.iter().any(|c| c.id == cid)
                            {
                                drop(active_bub);
                                *active_bubble_chat_id.borrow_mut() = None;
                            }
                        }
                        drop(list);

                        if let Some((fid, read_max)) = preferred {
                            *active_window_chat_id.borrow_mut() = Some(fid.clone());
                            right_stack.set_visible_child_name("chat");
                            let _ = tg_cmd_tx_init.send(TelegramCommand::LoadHistory {
                                chat_id: fid,
                                read_inbox_max_id: read_max,
                            });
                        }
                        needs_ui_refresh = true;
                        should_scroll_to_target = true;
                    }

                    TelegramEvent::UnreadMarked { chat_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.forced_unread = true;
                            chat.unread_count = chat.unread_count.max(1);
                            if chat.unread_divider_max_id.is_none() && chat.read_inbox_max_id > 0 {
                                chat.unread_divider_max_id = Some(chat.read_inbox_max_id);
                            }
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::PinnedChats(ids) => {
                        let mut list = sessions.borrow_mut();
                        for chat in list.iter_mut() {
                            if ids.contains(&chat.id) {
                                chat.pinned = true;
                            }
                        }
                        drop(list);
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::ChatPinned { chat_id, pinned } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.pinned = pinned;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::PinnedDialogsSynced(ids) => {
                        let mut list = sessions.borrow_mut();
                        for chat in list.iter_mut() {
                            if chat.id.starts_with("tg_") {
                                chat.pinned = ids.contains(&chat.id);
                            }
                        }
                        drop(list);
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::OutboxRead { chat_id, max_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.read_outbox_max_id = chat.read_outbox_max_id.max(max_id);
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::HistoryCleared { chat_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages.clear();
                            chat.pinned_msg_id = None;
                            chat.pinned_preview = None;
                            chat.pinned_messages.clear();
                            chat.forced_unread = false;
                            chat.unread_count = 0;
                            chat.unread_divider_max_id = None;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::PinnedMessageSynced {
                        chat_id,
                        msg_id,
                        preview,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            let changed = chat.pinned_msg_id != msg_id
                                || (preview.is_some() && chat.pinned_preview != preview);
                            chat.pinned_msg_id = msg_id.clone();
                            if preview.is_some() {
                                chat.pinned_preview = preview.clone();
                            } else if chat.pinned_msg_id.is_none() {
                                chat.pinned_preview = None;
                            }
                            // Un cambio en tiempo real sustituye la colección; la
                            // carga completa llega después y la reconstruye entera.
                            if let Some(id) = msg_id {
                                let text = preview
                                    .or_else(|| chat.pinned_preview.clone())
                                    .unwrap_or_else(|| "Mensaje fijado".to_string());
                                chat.pinned_messages = vec![(id, text)];
                            } else {
                                chat.pinned_messages.clear();
                            }
                            needs_ui_refresh |= changed;
                        }
                    }

                    TelegramEvent::PinnedMessagesSynced { chat_id, pins } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.pinned_msg_id = pins.first().map(|(id, _)| id.clone());
                            chat.pinned_preview = pins.first().map(|(_, preview)| preview.clone());
                            chat.pinned_messages = pins;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::ChatArchived { chat_id, archived } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.archived = archived;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::ChatMuted { chat_id, muted } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.muted = muted;
                            if !muted {
                                chat.mute_until = None;
                            }
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::PresenceUpdated { chat_id, presence } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.presence = Some(presence);
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::MessageReactionsUpdated {
                        chat_id,
                        msg_id,
                        reactions,
                        my_reaction,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                            && let Some(message) = chat.messages.iter_mut().find(|m| m.id == msg_id)
                        {
                            message.reactions = reactions;
                            message.my_reaction = my_reaction;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::EphemeralConsumed { chat_id, msg_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                            && let Some(message) = chat.messages.iter_mut().find(|m| m.id == msg_id)
                        {
                            message.ephemeral_consumed = true;
                            message.image_path = None;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::ChatDeleted { chat_id } => {
                        {
                            let mut list = sessions.borrow_mut();
                            list.retain(|c| c.id != chat_id);
                            if active_window_chat_id.borrow().as_deref() == Some(chat_id.as_str()) {
                                *active_window_chat_id.borrow_mut() =
                                    list.first().map(|c| c.id.clone());
                            }
                        }
                        if active_bubble_chat_id.borrow().as_deref() == Some(chat_id.as_str()) {
                            *active_bubble_chat_id.borrow_mut() = None;
                        }
                        right_stack.set_visible_child_name("home");
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::MessagesDeleted { chat_id, msg_ids } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages.retain(|msg| !msg_ids.contains(&msg.id));
                            chat.pinned_messages.retain(|(id, _)| !msg_ids.contains(id));
                            if chat
                                .pinned_msg_id
                                .as_ref()
                                .is_some_and(|pinned| msg_ids.contains(pinned))
                            {
                                chat.pinned_msg_id =
                                    chat.pinned_messages.first().map(|(id, _)| id.clone());
                                chat.pinned_preview =
                                    chat.pinned_messages.first().map(|(_, p)| p.clone());
                            }
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::HistoryTruncated { chat_id, before_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages.retain(|msg| msg.id.as_i64() >= before_id);
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::HistoryReloadRequested { chat_id } => {
                        let read_max = sessions
                            .borrow()
                            .iter()
                            .find(|c| c.id == chat_id)
                            .map(|c| c.read_inbox_max_id)
                            .unwrap_or(0);
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.history_loaded = false;
                        }
                        let _ = tg_cmd_tx_init.send(TelegramCommand::LoadHistory {
                            chat_id: chat_id.clone(),
                            read_inbox_max_id: read_max,
                        });
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::ReadStatesSynced(states) => {
                        let mut list = sessions.borrow_mut();
                        let mut changed = false;
                        for (cid, unread, read_in, read_out) in states {
                            if let Some(chat) = list.iter_mut().find(|c| c.id == cid) {
                                if chat.forced_unread {
                                    // Unsync posterior no debe borrar una marca explícita del usuario.
                                    chat.read_outbox_max_id = chat.read_outbox_max_id.max(read_out);
                                    continue;
                                }
                                // Comparar contra los valores que realmente se van a
                                // guardar. Si se compara contra el remoto y el local ya
                                // es mayor, el `max` no cambia nada pero el refresco se
                                // dispara en cada sincronización (parpadeo cada ~6 s).
                                let next_in = chat.read_inbox_max_id.max(read_in);
                                let next_out = chat.read_outbox_max_id.max(read_out);
                                let next_divider = if unread == 0 {
                                    None
                                } else {
                                    chat.unread_divider_max_id
                                };
                                if chat.unread_count != unread
                                    || chat.read_inbox_max_id != next_in
                                    || chat.read_outbox_max_id != next_out
                                    || chat.unread_divider_max_id != next_divider
                                {
                                    chat.unread_count = unread;
                                    chat.read_inbox_max_id = next_in;
                                    chat.read_outbox_max_id = next_out;
                                    chat.unread_divider_max_id = next_divider;
                                    changed = true;
                                }
                            }
                        }
                        drop(list);
                        if changed {
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::AvatarDownloaded {
                        chat_id,
                        avatar_path,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.avatar_path = Some(avatar_path);
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::HistoryLoaded { chat_id, messages } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages = messages;
                            chat.history_loaded = true;
                        }
                        needs_ui_refresh = true;
                        should_scroll_to_target = true;
                    }

                    TelegramEvent::MessageMediaDownloaded {
                        chat_id,
                        msg_id,
                        image_path,
                        media_kind,
                    } => {
                        let mut open_request: Option<(PathBuf, MessageExpiration, MediaKind)> =
                            None;
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                            && let Some(m) = chat.messages.iter_mut().find(|m| m.id == msg_id)
                        {
                            m.image_path = Some(image_path.clone());
                            m.media_kind = media_kind;
                            m.media_state = MediaDownloadState::Ready;
                            m.is_sticker = media_kind == MediaKind::Sticker;
                            let expiration = MessageExpiration::from_ttl(m.ttl_seconds);
                            if expiration.is_ephemeral() && !m.ephemeral_consumed {
                                open_request = Some((image_path.clone(), expiration, media_kind));
                            }
                            needs_ui_refresh = true;
                        }
                        // Si el usuario pulsó «descargar para ver», el visor se abre
                        // al terminar la descarga: no hace falta un segundo clic.
                        if let Some((path, expiration, kind)) = open_request {
                            let sessions_cb = Rc::clone(&sessions);
                            let tg_cb = tg_cmd_tx_init.clone();
                            let cid_cb = chat_id.clone();
                            let mid_cb = msg_id.clone();
                            let on_close: Rc<dyn Fn()> = Rc::new(move || {
                                if let Some(chat) = sessions_cb
                                    .borrow_mut()
                                    .iter_mut()
                                    .find(|chat| chat.id == cid_cb)
                                    && let Some(message) =
                                        chat.messages.iter_mut().find(|m| m.id == mid_cb)
                                {
                                    message.ephemeral_consumed = true;
                                    message.image_path = None;
                                }
                                let _ = tg_cb.send(TelegramCommand::ConsumeEphemeral {
                                    chat_id: cid_cb.clone(),
                                    msg_id: mid_cb.clone(),
                                });
                                trigger_refresh();
                            });
                            open_ephemeral_viewer(&path, expiration, kind, on_close);
                        }
                    }

                    TelegramEvent::MessageMediaDownloadFailed {
                        chat_id,
                        msg_id,
                        reason,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                            && let Some(m) = chat.messages.iter_mut().find(|m| m.id == msg_id)
                        {
                            // Un archivo ya publicado no se invalida por el fallo
                            // de otra descarga duplicada.
                            if m.image_path.is_none() {
                                m.media_state = MediaDownloadState::Failed;
                            }
                            needs_ui_refresh = true;
                        }
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel
                                .feedback_lbl
                                .set_text(&format!("⚠️ No se pudo descargar: {reason}"));
                        }
                    }

                    TelegramEvent::MessageContextLoaded {
                        chat_id,
                        messages,
                        target_id,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages = messages;
                            chat.history_loaded = true;
                        }
                        *history_context.borrow_mut() = Some(chat_id);
                        *pending_navigation.borrow_mut() = Some(target_id);
                        needs_ui_refresh = true;
                    }

                    TelegramEvent::MessageNavigationFailed {
                        chat_id: _,
                        msg_id: _,
                        reason,
                    } => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Telegram) {
                            panel
                                .feedback_lbl
                                .set_text(&format!("⚠️ No se pudo abrir el mensaje: {reason}"));
                        }
                    }

                    TelegramEvent::MessageSearchResults {
                        chat_id,
                        query,
                        generation,
                        messages,
                    } => {
                        let mut state = remote_search.borrow_mut();
                        if state.generation == generation
                            && state.query == query
                            && state.chat_id.as_ref() == Some(&chat_id)
                        {
                            state.loading = false;
                            state.error = None;
                            state.results = messages;
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::MessageSearchFailed {
                        chat_id,
                        query,
                        generation,
                        reason,
                    } => {
                        let mut state = remote_search.borrow_mut();
                        if state.generation == generation
                            && state.query == query
                            && state.chat_id.as_ref() == Some(&chat_id)
                        {
                            state.loading = false;
                            state.error = Some(reason);
                            needs_ui_refresh = true;
                        }
                    }

                    TelegramEvent::IncomingMessage {
                        chat_id,
                        contact_name,
                        message,
                    } => {
                        let (refresh, scroll) = apply_incoming_message(
                            &sessions,
                            &pending_sends,
                            &active_window_chat_id,
                            &active_bubble_chat_id,
                            &at_bottom_events,
                            Some(&tg_cmd_tx_init),
                            None,
                            chat_id,
                            contact_name,
                            message,
                            "Telegram",
                            "T",
                            "service-telegram",
                            false,
                        );
                        needs_ui_refresh |= refresh;
                        should_scroll_bottom |= scroll;
                    }
                }
            }

            // Eventos del motor de Signal: su panel es independiente del de Telegram.
            while let Ok(ev) = sg_event_rx.try_recv() {
                match ev {
                    SignalEvent::NotLinked => {
                        accounts.borrow_mut().mark_logged_out(BackendKind::Signal);
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.hide_qr();
                            paint_status_badge(
                                &panel.status_badge,
                                "Sin conectar",
                                "status-pill-warn",
                            );
                            panel.feedback_lbl.set_text(
                                "Signal: vincula este dispositivo escaneando un código QR.",
                            );
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::Connected { status_text } => {
                        accounts.borrow_mut().mark_connected(BackendKind::Signal);
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(&panel.status_badge, "Conectado", "status-pill-ok");
                            panel.hide_qr();
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::Disconnected { status_text } => {
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Signal, AccountState::Error);
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.feedback_lbl.set_text(&status_text);
                            paint_status_badge(
                                &panel.status_badge,
                                "Reconectando...",
                                "status-pill-warn",
                            );
                            panel.qr_frame.set_visible(false);
                            panel.expires_at.borrow_mut().take();
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::QrReady {
                        url: _url,
                        svg,
                        valid_for,
                    } => {
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Signal, AccountState::AwaitingQr);
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            if let Ok(texture) =
                                gdk::Texture::from_bytes(&glib::Bytes::from(svg.as_bytes()))
                            {
                                panel.qr_image.set_paintable(Some(&texture));
                            }
                            *panel.expires_at.borrow_mut() =
                                Some(Instant::now() + Duration::from_secs(valid_for));
                            panel.qr_frame.set_visible(true);
                            paint_status_badge(
                                &panel.status_badge,
                                "Esperando QR",
                                "status-pill-warn",
                            );
                            panel
                                .feedback_lbl
                                .set_text("Escanea el código con Signal en tu móvil.");
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::QrCancelled => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.expires_at.borrow_mut().take();
                            panel.qr_frame.set_visible(false);
                        }
                    }

                    SignalEvent::AuthError(err) => {
                        // Un fallo al revincular no debe borrar una sesión anterior válida.
                        accounts
                            .borrow_mut()
                            .set_state(BackendKind::Signal, AccountState::Error);
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.expires_at.borrow_mut().take();
                            panel.qr_frame.set_visible(false);
                            panel.feedback_lbl.set_text(&format!("⚠️ {err}"));
                            paint_status_badge(&panel.status_badge, "Error", "status-pill-error");
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::HistoryLoaded { chat_id, messages } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages = messages;
                            chat.history_loaded = true;
                        }
                        needs_ui_refresh = true;
                        should_scroll_to_target = true;
                    }

                    SignalEvent::OlderHistoryLoaded { chat_id, messages } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            let existing: Vec<MessageId> = chat
                                .messages
                                .iter()
                                .map(|message| message.id.clone())
                                .collect();
                            let mut merged: Vec<MockMessage> = messages
                                .into_iter()
                                .filter(|message| !existing.contains(&message.id))
                                .collect();
                            merged.append(&mut chat.messages);
                            chat.messages = merged;
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::ReactionReceived {
                        chat_id,
                        msg_id,
                        emoji,
                        remove,
                    } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                            && let Some(message) = chat.messages.iter_mut().find(|m| m.id == msg_id)
                        {
                            if remove {
                                if let Some(index) = message
                                    .reactions
                                    .iter()
                                    .position(|(value, _)| value == &emoji)
                                {
                                    if message.reactions[index].1 > 1 {
                                        message.reactions[index].1 -= 1;
                                    } else {
                                        message.reactions.remove(index);
                                    }
                                }
                            } else if let Some((_, count)) = message
                                .reactions
                                .iter_mut()
                                .find(|(value, _)| value == &emoji)
                            {
                                *count += 1;
                            } else {
                                message.reactions.push((emoji, 1));
                            }
                            needs_ui_refresh = true;
                        }
                    }

                    SignalEvent::MessageDeleted { chat_id, msg_id } => {
                        if let Some(chat) =
                            sessions.borrow_mut().iter_mut().find(|c| c.id == chat_id)
                        {
                            chat.messages.retain(|message| message.id != msg_id);
                            needs_ui_refresh = true;
                        }
                    }

                    SignalEvent::ImportFinished { chats, messages } => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.feedback_lbl.set_text(&format!(
                                "Historial importado: {messages} mensajes en {chats} chats."
                            ));
                        }
                        needs_ui_refresh = true;
                    }

                    SignalEvent::OperationError(err) => {
                        if let Some(panel) = auth_panels.get(&BackendKind::Signal) {
                            panel.feedback_lbl.set_text(&format!("⚠️ {err}"));
                        }
                    }

                    SignalEvent::ChatsLoaded(sg_chats) => {
                        let mut list = sessions.borrow_mut();
                        // Reconstruir la lista no debe borrar el historial ya recibido ni
                        // los ajustes locales (silenciado, oculto, contador de no leídos).
                        let mut previous: HashMap<ChatId, ChatSession> = list
                            .iter()
                            .filter(|c| c.service_name == "Signal")
                            .map(|c| (c.id.clone(), c.clone()))
                            .collect();
                        list.retain(|c| c.service_name != "Signal");
                        for mut chat in sg_chats {
                            if let Some(old) = previous.remove(&chat.id) {
                                chat.messages = old.messages;
                                chat.avatar_path = old.avatar_path;
                                chat.dismissed = old.dismissed;
                                chat.archived = old.archived;
                                chat.muted = old.muted;
                                chat.mute_until = old.mute_until;
                                chat.folder_id = old.folder_id;
                                chat.forced_unread = old.forced_unread;
                                chat.unread_count = old.unread_count;
                                chat.read_inbox_max_id =
                                    chat.read_inbox_max_id.max(old.read_inbox_max_id);
                                chat.read_outbox_max_id = old.read_outbox_max_id;
                                chat.unread_divider_max_id = old.unread_divider_max_id;
                                chat.history_loaded = old.history_loaded;
                                chat.pinned = old.pinned;
                            }
                            list.push(chat);
                        }
                        // Un chat que ya no esté en contactos/grupos pero tenga mensajes
                        // se conserva. El chat abierto también, aunque todavía no haya
                        // cargado historial: si no, el panel se queda sin conversación.
                        let active_win = active_window_chat_id.borrow().clone();
                        let active_bub = active_bubble_chat_id.borrow().clone();
                        for (_, old) in previous {
                            let is_active = active_win.as_ref() == Some(&old.id)
                                || active_bub.as_ref() == Some(&old.id);
                            if !old.messages.is_empty() || is_active {
                                list.push(old);
                            }
                        }
                        // Una lista nueva puede dejar huérfana la burbuja activa.
                        let active_bub = active_bubble_chat_id.borrow().clone();
                        if let Some(cid) = active_bub
                            && !list.iter().any(|c| c.id == cid)
                        {
                            *active_bubble_chat_id.borrow_mut() = None;
                        }
                        let preferred = list
                            .iter()
                            .find(|c| {
                                c.service_name == "Signal" && c.matches_tab(CenterTab::Direct)
                            })
                            .or_else(|| list.iter().find(|c| c.service_name == "Signal"))
                            .map(|c| c.id.clone());
                        drop(list);
                        // No robar el chat abierto si ya hay uno (por ejemplo, Telegram).
                        if active_window_chat_id.borrow().is_none()
                            && let Some(id) = preferred
                        {
                            *active_window_chat_id.borrow_mut() = Some(id);
                            right_stack.set_visible_child_name("chat");
                        }
                        needs_ui_refresh = true;
                        should_scroll_to_target = true;
                    }

                    SignalEvent::IncomingMessage {
                        chat_id,
                        contact_name,
                        message,
                    } => {
                        let (refresh, scroll) = apply_incoming_message(
                            &sessions,
                            &pending_sends,
                            &active_window_chat_id,
                            &active_bubble_chat_id,
                            &at_bottom_events,
                            None,
                            Some(&sg_cmd_tx_init),
                            chat_id,
                            contact_name,
                            message,
                            "Signal",
                            "S",
                            "service-signal",
                            true,
                        );
                        needs_ui_refresh |= refresh;
                        should_scroll_bottom |= scroll;
                    }
                }
            }

            // Cuenta atrás de cada QR, por servicio.
            for panel in auth_panels.values() {
                let expires = *panel.expires_at.borrow();
                if let Some(expires) = expires {
                    let remaining = expires.saturating_duration_since(Instant::now()).as_secs();
                    panel
                        .qr_countdown_lbl
                        .set_text(&format!("Se renueva automáticamente en {remaining} s"));
                    if remaining == 0 {
                        panel.expires_at.borrow_mut().take();
                    }
                }
            }

            if needs_ui_refresh {
                trigger_refresh();
            }
            // Navegación a un mensaje recuperado fuera del historial reciente:
            // se desplaza usando la posición real del widget ya renderizado.
            if let Some(target) = pending_navigation.borrow_mut().take() {
                if active_window_chat_id.borrow().is_some() {
                    scroll_to_message_later(&win_messages_scroll, &win_messages_box, &target);
                }
                if active_bubble_chat_id.borrow().is_some() {
                    scroll_to_message_later(&bubble_scroll, &bubble_messages_box, &target);
                }
            }
            if should_scroll_to_target {
                let win_anchor = win_unread_anchor.borrow().clone();
                scroll_to_unread_or_bottom_later(
                    &win_messages_scroll,
                    &win_messages_box,
                    win_anchor,
                );
                let bub_anchor = bubble_unread_anchor.borrow().clone();
                scroll_to_unread_or_bottom_later(&bubble_scroll, &bubble_messages_box, bub_anchor);
            } else if should_scroll_bottom {
                scroll_to_bottom_later(&win_messages_scroll);
                scroll_to_bottom_later(&bubble_scroll);
            }

            glib::ControlFlow::Continue
        });
    }

    // Conectar al arrancar: con sesión guardada se reanuda; sin ella se abre el Inicio.
    if !mock_mode {
        let tg_cmd_tx_start = tg_cmd_tx.clone();
        let _ = tg_cmd_tx_start.send(TelegramCommand::ConnectAndCheck);
        let sg_cmd_tx_start = sg_cmd_tx.clone();
        let _ = sg_cmd_tx_start.send(SignalCommand::ConnectAndCheck);
    } else {
        // En modo demo el chat se selecciona antes de que exista el flujo de
        // `HistoryLoaded`; sin esto la conversación arranca a mitad del historial.
        scroll_to_bottom_later(&win_messages_scroll);
    }

    // ========================================================================
    // 5. CONEXIÓN DE BOTONES DE SINCRONIZACIÓN, ENVÍO, RESPUESTA Y EDICIÓN
    // ========================================================================
    // Navegación entre las cuatro pantallas: cada botón abre su página y el
    // estado de las sesiones no cambia al moverse por ellas.
    {
        let app_stack = app_stack.clone();
        let config = Rc::clone(&config);
        btn_welcome_start.connect_clicked(move |_| {
            {
                let mut cfg = config.borrow_mut();
                cfg.welcome_seen = true;
                cfg.save();
            }
            app_stack.set_visible_child_name("services");
            trigger_refresh();
        });
    }
    {
        let app_stack = app_stack.clone();
        btn_services_nav.connect_clicked(move |_| {
            app_stack.set_visible_child_name("services");
        });
    }
    {
        let app_stack = app_stack.clone();
        btn_settings.connect_clicked(move |_| {
            app_stack.set_visible_child_name("settings");
        });
    }
    {
        let app_stack = app_stack.clone();
        btn_open_services.connect_clicked(move |_| {
            app_stack.set_visible_child_name("services");
        });
    }
    {
        let app_stack = app_stack.clone();
        btn_quick_sync_tg.connect_clicked(move |_| {
            app_stack.set_visible_child_name("services");
        });
    }
    {
        let app_stack = app_stack.clone();
        let right_stack = right_stack.clone();
        btn_nav_chats.connect_clicked(move |_| {
            app_stack.set_visible_child_name("chats");
            right_stack.set_visible_child_name("chat");
        });
    }

    {
        let search_query = Rc::clone(&search_query);
        search_entry.connect_changed(move |entry| {
            *search_query.borrow_mut() = entry.text().to_string();
            trigger_refresh();
        });
    }

    // Envío / Edición / Respuesta desde Modo Ventana
    {
        let win_entry_ref = win_entry.clone();
        let active_window_chat_id = Rc::clone(&active_window_chat_id);
        let sessions = Rc::clone(&sessions);
        let window_compose_action = Rc::clone(&window_compose_action);
        let pending_sends = Rc::clone(&pending_sends);
        let tg_cmd_tx = tg_cmd_tx.clone();
        let sg_cmd_tx = sg_cmd_tx.clone();
        let win_scroll_ref = win_messages_scroll.clone();

        let send_from_window = move || {
            let text = win_entry_ref.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            if let Some(cid) = active_window_chat_id.borrow().clone() {
                let active_action = window_compose_action.borrow_mut().take();

                if let Some(ComposeAction::Edit {
                    chat_id: ref edit_cid,
                    ref msg_id,
                    ..
                }) = active_action
                    && *edit_cid == cid
                {
                    if let Some(chat) = sessions.borrow_mut().iter_mut().find(|c| c.id == cid)
                        && let Some(m) = chat.messages.iter_mut().find(|m| m.id == *msg_id)
                    {
                        m.text = text.clone();
                        m.markup_text = escape_and_autolink_segment(&text);
                        m.preview_text = text.clone();
                        m.edited = true;
                    }
                    if cid.starts_with("tg_") && !msg_id.is_zero() {
                        let _ = tg_cmd_tx.send(TelegramCommand::EditMessage {
                            chat_id: cid,
                            msg_id: msg_id.clone(),
                            new_text: text,
                        });
                    }
                    win_entry_ref.set_text("");
                    trigger_refresh();
                    return;
                }

                let (reply_id, reply_author, reply_preview) = match active_action {
                    Some(ComposeAction::Reply {
                        chat_id: rep_cid,
                        msg_id,
                        sender,
                        author_id,
                        preview,
                    }) if rep_cid == cid => (
                        Some(msg_id),
                        author_id,
                        Some(format!("{}: {}", sender, preview)),
                    ),
                    _ => (None, None, None),
                };

                let mut list = sessions.borrow_mut();
                if let Some(pos) = list.iter().position(|c| c.id == cid) {
                    let mut chat = list.remove(pos);
                    chat.forced_unread = false;
                    chat.unread_count = 0;
                    chat.unread_divider_max_id = None;
                    chat.messages.push(make_simple_mock_msg(
                        MessageId::default(),
                        "Tú",
                        &text,
                        "Ahora",
                        true,
                        reply_id.clone(),
                        reply_preview,
                    ));
                    list.insert(0, chat);
                }
                drop(list);

                if cid.starts_with("tg_") {
                    pending_sends
                        .borrow_mut()
                        .entry(cid.clone())
                        .or_default()
                        .push_back(text.clone());
                    let _ = tg_cmd_tx.send(TelegramCommand::SendMessage {
                        chat_id: cid,
                        text,
                        reply_to_msg_id: reply_id,
                    });
                } else if cid.starts_with("sg_") {
                    // El eco de Signal llega como mensaje saliente; la cola permite
                    // actualizar la burbuja local en lugar de duplicarla.
                    pending_sends
                        .borrow_mut()
                        .entry(cid.clone())
                        .or_default()
                        .push_back(text.clone());
                    let _ = sg_cmd_tx.send(SignalCommand::SendMessage {
                        chat_id: cid,
                        text,
                        reply_to_msg_id: reply_id,
                        reply_to_author: reply_author,
                    });
                }
                win_entry_ref.set_text("");
                trigger_refresh();
                scroll_to_bottom_later(&win_scroll_ref);
            }
        };

        win_entry.connect_activate(move |_| {
            send_from_window();
        });
    }

    // Envío / Edición / Respuesta desde Modo Burbuja
    {
        let bubble_entry_ref = bubble_entry.clone();
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let sessions = Rc::clone(&sessions);
        let bubble_compose_action = Rc::clone(&bubble_compose_action);
        let pending_sends = Rc::clone(&pending_sends);
        let tg_cmd_tx = tg_cmd_tx.clone();
        let sg_cmd_tx = sg_cmd_tx.clone();
        let bubble_scroll_ref = bubble_scroll.clone();

        let send_from_bubble = move || {
            let text = bubble_entry_ref.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            if let Some(cid) = active_bubble_chat_id.borrow().clone() {
                let active_action = bubble_compose_action.borrow_mut().take();

                if let Some(ComposeAction::Edit {
                    chat_id: ref edit_cid,
                    ref msg_id,
                    ..
                }) = active_action
                    && *edit_cid == cid
                {
                    if let Some(chat) = sessions.borrow_mut().iter_mut().find(|c| c.id == cid)
                        && let Some(m) = chat.messages.iter_mut().find(|m| m.id == *msg_id)
                    {
                        m.text = text.clone();
                        m.markup_text = escape_and_autolink_segment(&text);
                        m.preview_text = text.clone();
                        m.edited = true;
                    }
                    if cid.starts_with("tg_") && !msg_id.is_zero() {
                        let _ = tg_cmd_tx.send(TelegramCommand::EditMessage {
                            chat_id: cid,
                            msg_id: msg_id.clone(),
                            new_text: text,
                        });
                    }
                    bubble_entry_ref.set_text("");
                    trigger_refresh();
                    return;
                }

                let (reply_id, reply_author, reply_preview) = match active_action {
                    Some(ComposeAction::Reply {
                        chat_id: rep_cid,
                        msg_id,
                        sender,
                        author_id,
                        preview,
                    }) if rep_cid == cid => (
                        Some(msg_id),
                        author_id,
                        Some(format!("{}: {}", sender, preview)),
                    ),
                    _ => (None, None, None),
                };

                let mut list = sessions.borrow_mut();
                if let Some(pos) = list.iter().position(|c| c.id == cid) {
                    let mut chat = list.remove(pos);
                    chat.forced_unread = false;
                    chat.unread_count = 0;
                    chat.unread_divider_max_id = None;
                    chat.messages.push(make_simple_mock_msg(
                        MessageId::default(),
                        "Tú",
                        &text,
                        "Ahora",
                        true,
                        reply_id.clone(),
                        reply_preview,
                    ));
                    list.insert(0, chat);
                }
                drop(list);

                if cid.starts_with("tg_") {
                    pending_sends
                        .borrow_mut()
                        .entry(cid.clone())
                        .or_default()
                        .push_back(text.clone());
                    let _ = tg_cmd_tx.send(TelegramCommand::SendMessage {
                        chat_id: cid,
                        text,
                        reply_to_msg_id: reply_id,
                    });
                } else if cid.starts_with("sg_") {
                    // El eco de Signal llega como mensaje saliente; la cola permite
                    // actualizar la burbuja local en lugar de duplicarla.
                    pending_sends
                        .borrow_mut()
                        .entry(cid.clone())
                        .or_default()
                        .push_back(text.clone());
                    let _ = sg_cmd_tx.send(SignalCommand::SendMessage {
                        chat_id: cid,
                        text,
                        reply_to_msg_id: reply_id,
                        reply_to_author: reply_author,
                    });
                }
                bubble_entry_ref.set_text("");
                trigger_refresh();
                scroll_to_bottom_later(&bubble_scroll_ref);
            }
        };

        bubble_entry.connect_activate(move |_| {
            send_from_bubble();
        });
    }

    let switch_to_bubble_mode = {
        let main_window = main_window.clone();
        let main_paned = main_paned.clone();
        let bubble_window = bubble_window.clone();
        let config = Rc::clone(&config);
        let recalculate_layout = Rc::clone(&recalculate_layout);
        move || {
            let w = main_window.width();
            let h = main_window.height();
            let col_w = main_paned.position();
            if w > 400 && h > 300 {
                let mut cfg = config.borrow_mut();
                cfg.win_w = w;
                cfg.win_h = h;
                if col_w >= MIN_CONTACTS_COL_W {
                    cfg.contacts_col_w = col_w.clamp(MIN_CONTACTS_COL_W, MAX_CONTACTS_COL_W);
                }
                cfg.save();
            }
            main_window.set_visible(false);
            bubble_window.set_default_size(1, 1);
            recalculate_layout();
            bubble_window.set_visible(true);
            bubble_window.present();
        }
    };

    {
        let to_bubble = switch_to_bubble_mode.clone();
        btn_top_to_bubble.connect_clicked(move |_| {
            to_bubble();
        });
    }
    {
        let main_window = main_window.clone();
        let bubble_window = bubble_window.clone();
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let active_window_chat_id = Rc::clone(&active_window_chat_id);
        let right_stack = right_stack.clone();
        let win_scroll_ref = win_messages_scroll.clone();
        let win_box_ref = win_messages_box.clone();
        let win_anchor_ref = Rc::clone(&win_unread_anchor);

        btn_bubble_to_window.connect_clicked(move |_| {
            if let Some(cid) = active_bubble_chat_id.borrow().clone() {
                *active_window_chat_id.borrow_mut() = Some(cid);
            }
            right_stack.set_visible_child_name("chat");
            bubble_window.set_visible(false);
            main_window.set_visible(true);
            main_window.present();
            trigger_refresh();
            let anchor = win_anchor_ref.borrow().clone();
            scroll_to_unread_or_bottom_later(&win_scroll_ref, &win_box_ref, anchor);
        });
    }

    {
        let expanded = Rc::clone(&expanded);
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let chat_panel = chat_panel.clone();
        let strip_box = strip_box.clone();
        let bubble_window = bubble_window.clone();

        master_btn.connect_clicked(move |_| {
            let now = !*expanded.borrow();
            *expanded.borrow_mut() = now;
            if !now {
                *active_bubble_chat_id.borrow_mut() = None;
                chat_panel.set_visible(false);
                strip_box.set_visible(false);
                bubble_window.set_default_size(1, 1);
            }
            trigger_refresh();
        });
    }

    {
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let chat_panel = chat_panel.clone();
        let bubble_window = bubble_window.clone();
        btn_collapse_panel.connect_clicked(move |_| {
            *active_bubble_chat_id.borrow_mut() = None;
            chat_panel.set_visible(false);
            bubble_window.set_default_size(1, 1);
            trigger_refresh();
        });
    }

    {
        let active_bubble_chat_id = Rc::clone(&active_bubble_chat_id);
        let sessions = Rc::clone(&sessions);
        let chat_panel = chat_panel.clone();
        let bubble_window = bubble_window.clone();
        btn_dismiss_bubble.connect_clicked(move |_| {
            if let Some(cid) = active_bubble_chat_id.borrow_mut().take()
                && let Some(c) = sessions.borrow_mut().iter_mut().find(|c| c.id == cid)
            {
                c.dismissed = true;
            }
            chat_panel.set_visible(false);
            bubble_window.set_default_size(1, 1);
            trigger_refresh();
        });
    }

    {
        let config = Rc::clone(&config);
        btn_toggle_dir.connect_clicked(move |btn| {
            let next = match config.borrow().direction {
                ExpandDirection::Vertical => ExpandDirection::Horizontal,
                ExpandDirection::Horizontal => ExpandDirection::Vertical,
            };
            {
                let mut cfg = config.borrow_mut();
                cfg.direction = next;
                cfg.save();
            }
            btn.set_label(next.toggle_label());
            trigger_refresh();
        });
    }

    {
        let sessions = Rc::clone(&sessions);
        btn_restore_dismissed.connect_clicked(move |_| {
            for s in sessions.borrow_mut().iter_mut() {
                s.dismissed = false;
            }
            trigger_refresh();
        });
    }

    // Arrastre de la Burbuja Maestra
    {
        let drag = GestureDrag::new();
        let start_pos = Rc::new(RefCell::new((0, 0)));
        let is_dragging = Rc::new(RefCell::new(false));
        let expanded_drag = Rc::clone(&expanded);
        let config_drag = Rc::clone(&config);
        let bubble_win_drag = bubble_window.clone();

        let sp_begin = Rc::clone(&start_pos);
        let id_begin = Rc::clone(&is_dragging);
        let cfg_begin = Rc::clone(&config_drag);
        let exp_begin = Rc::clone(&expanded_drag);
        drag.connect_drag_begin(move |gesture, _, _| {
            if *exp_begin.borrow() {
                gesture.set_state(gtk4::EventSequenceState::Denied);
                return;
            }
            let cfg = cfg_begin.borrow();
            *sp_begin.borrow_mut() = (cfg.x, cfg.y);
            *id_begin.borrow_mut() = false;
        });

        let sp_upd = Rc::clone(&start_pos);
        let id_upd = Rc::clone(&is_dragging);
        let cfg_upd = Rc::clone(&config_drag);
        let exp_upd = Rc::clone(&expanded_drag);
        let win_upd = bubble_win_drag.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            if *exp_upd.borrow() {
                return;
            }
            if dx.abs() > 4.0 || dy.abs() > 4.0 {
                *id_upd.borrow_mut() = true;
            }
            if *id_upd.borrow() {
                let (sx, sy) = *sp_upd.borrow();
                let nx = (sx + dx as i32).max(4);
                let ny = (sy + dy as i32).max(4);
                win_upd.set_margin(Edge::Left, nx);
                win_upd.set_margin(Edge::Top, ny);
                let mut cfg = cfg_upd.borrow_mut();
                cfg.x = nx;
                cfg.y = ny;
            }
        });

        let id_end = Rc::clone(&is_dragging);
        let cfg_end = Rc::clone(&config_drag);
        drag.connect_drag_end(move |gesture, _, _| {
            if *id_end.borrow() {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                cfg_end.borrow().save();
            }
        });

        master_btn.add_controller(drag);
    }

    // Redimensionado nativo desde bordes/esquinas del panel de chat flotante
    {
        let current_edge = Rc::new(RefCell::new(ResizeEdge::None));
        let start_size = Rc::new(RefCell::new((DEFAULT_PANEL_W, DEFAULT_PANEL_H)));

        let motion = EventControllerMotion::new();
        motion.set_propagation_phase(PropagationPhase::Capture);
        let panel_motion = chat_panel.clone();
        let win_motion = bubble_window.clone();
        let edge_motion = Rc::clone(&current_edge);
        let resizing_motion = Rc::clone(&is_resizing_panel);

        motion.connect_motion(move |_, x, y| {
            if *resizing_motion.borrow() {
                return;
            }
            let w = panel_motion.width() as f64;
            let h = panel_motion.height() as f64;
            let left = x < RESIZE_BORDER;
            let right = x > (w - RESIZE_BORDER);
            let top = y < RESIZE_BORDER;
            let bottom = y > (h - RESIZE_BORDER);

            let edge = match (top, bottom, left, right) {
                (true, _, true, _) => ResizeEdge::TopLeft,
                (true, _, _, true) => ResizeEdge::TopRight,
                (_, true, true, _) => ResizeEdge::BottomLeft,
                (_, true, _, true) => ResizeEdge::BottomRight,
                (true, _, _, _) => ResizeEdge::Top,
                (_, true, _, _) => ResizeEdge::Bottom,
                (_, _, true, _) => ResizeEdge::Left,
                (_, _, _, true) => ResizeEdge::Right,
                _ => ResizeEdge::None,
            };

            *edge_motion.borrow_mut() = edge;
            win_motion.set_cursor_from_name(edge.cursor_name());
        });

        let win_leave = bubble_window.clone();
        let resizing_leave = Rc::clone(&is_resizing_panel);
        motion.connect_leave(move |_| {
            if !*resizing_leave.borrow() {
                win_leave.set_cursor_from_name(None);
            }
        });
        chat_panel.add_controller(motion);

        let resize_drag = GestureDrag::new();
        resize_drag.set_propagation_phase(PropagationPhase::Capture);
        let edge_begin = Rc::clone(&current_edge);
        let size_begin = Rc::clone(&start_size);
        let cfg_begin = Rc::clone(&config);
        let resizing_begin = Rc::clone(&is_resizing_panel);
        resize_drag.connect_drag_begin(move |gesture, _, _| {
            if *edge_begin.borrow() == ResizeEdge::None {
                gesture.set_state(gtk4::EventSequenceState::Denied);
                return;
            }
            *resizing_begin.borrow_mut() = true;
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            let cfg = cfg_begin.borrow();
            *size_begin.borrow_mut() = (cfg.panel_w, cfg.panel_h);
        });

        let edge_upd = Rc::clone(&current_edge);
        let size_upd = Rc::clone(&start_size);
        let cfg_upd = Rc::clone(&config);
        let panel_upd = chat_panel.clone();
        let win_upd = bubble_window.clone();
        resize_drag.connect_drag_update(move |_, dx, dy| {
            let edge = *edge_upd.borrow();
            if edge == ResizeEdge::None {
                return;
            }
            let (sw, sh) = *size_upd.borrow();
            let mut nw = sw;
            let mut nh = sh;

            match edge {
                ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight => {
                    nw = (sw + dx as i32).clamp(MIN_PANEL_W, MAX_PANEL_W);
                }
                ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft => {
                    nw = (sw - dx as i32).clamp(MIN_PANEL_W, MAX_PANEL_W);
                }
                _ => {}
            }
            match edge {
                ResizeEdge::Bottom | ResizeEdge::BottomLeft | ResizeEdge::BottomRight => {
                    nh = (sh + dy as i32).clamp(MIN_PANEL_H, MAX_PANEL_H);
                }
                ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight => {
                    nh = (sh - dy as i32).clamp(MIN_PANEL_H, MAX_PANEL_H);
                }
                _ => {}
            }

            panel_upd.set_size_request(nw, nh);
            win_upd.set_default_size(1, 1);
            {
                let mut cfg = cfg_upd.borrow_mut();
                cfg.panel_w = nw;
                cfg.panel_h = nh;
            }
        });

        let cfg_end = Rc::clone(&config);
        let resizing_end = Rc::clone(&is_resizing_panel);
        let win_end = bubble_window.clone();
        let recalc_end = Rc::clone(&recalculate_layout);
        resize_drag.connect_drag_end(move |_, _, _| {
            *resizing_end.borrow_mut() = false;
            win_end.set_cursor_from_name(None);
            cfg_end.borrow().save();
            recalc_end();
        });
        chat_panel.add_controller(resize_drag);
    }

    {
        let config = Rc::clone(&config);
        let main_paned = main_paned.clone();
        let app_ref = app.clone();
        main_window.connect_close_request(move |win| {
            let w = win.width();
            let h = win.height();
            let col_w = main_paned.position();
            if w > 400 && h > 300 {
                let mut cfg = config.borrow_mut();
                cfg.win_w = w;
                cfg.win_h = h;
                if col_w >= MIN_CONTACTS_COL_W {
                    cfg.contacts_col_w = col_w.clamp(MIN_CONTACTS_COL_W, MAX_CONTACTS_COL_W);
                }
                cfg.save();
            }
            app_ref.quit();
            glib::Propagation::Proceed
        });
    }

    trigger_refresh();
    bubble_window.set_visible(false);
    main_window.set_visible(true);
    main_window.present();
}

fn is_rebuilding_panel_or_ui(flag: &Rc<RefCell<bool>>) -> Rc<RefCell<bool>> {
    Rc::clone(flag)
}

#[cfg(test)]
mod tests {
    use crate::backends::telegram::format_telegram_markup;
    use crate::util::format_compact_count;

    #[test]
    fn procesa_entidades_y_enlaces_sin_romper_markup() {
        let markup = format_telegram_markup("Hola https://example.com y <mundo>", None);
        assert!(markup.contains("<a href=\"https://example.com\">"));
        assert!(markup.contains("&lt;mundo&gt;"));
    }

    #[test]
    fn compacta_contadores() {
        assert_eq!(format_compact_count(999), "999");
        assert_eq!(format_compact_count(1500), "1.5K");
        assert_eq!(format_compact_count(2_500_000), "2.5M");
    }
}
