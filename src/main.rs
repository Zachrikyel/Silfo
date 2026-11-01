use gtk4::gdk;
use gtk4::glib;
use gtk4::pango::{EllipsizeMode, WrapMode};
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CssProvider, Entry,
    EventControllerMotion, GestureDrag, Label, Orientation, Overlay, PolicyType, ScrolledWindow,
    Widget,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::RefCell;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

const APP_ID: &str = "org.zachrikyel.burbujas";

// Dimensiones base y límites de redimensionamiento del panel de chat
const MASTER_SIZE: i32 = 64;
const CHAT_BUBBLE_SIZE: i32 = 54;
const STRIP_SPACING: i32 = 8;
const DOCK_SPACING: i32 = 10;
const ROOT_SPACING: i32 = 10;

const DEFAULT_PANEL_W: i32 = 320;
const DEFAULT_PANEL_H: i32 = 370;
const MIN_PANEL_W: i32 = 260;
const MAX_PANEL_W: i32 = 680;
const MIN_PANEL_H: i32 = 260;
const MAX_PANEL_H: i32 = 780;

const EDGE_SAFETY_MARGIN: i32 = 12;
const RESIZE_BORDER_PX: f64 = 12.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpandDirection {
    Vertical,   // Tira de burbujas en vertical, panel al lado (izquierda o derecha)
    Horizontal, // Tira de burbujas en horizontal, panel debajo o arriba
}

impl ExpandDirection {
    fn as_str(self) -> &'static str {
        match self {
            ExpandDirection::Vertical => "vertical",
            ExpandDirection::Horizontal => "horizontal",
        }
    }

    fn from_str(s: &str) -> Self {
        match s.trim() {
            "horizontal" => ExpandDirection::Horizontal,
            _ => ExpandDirection::Vertical,
        }
    }

    fn strip_orientation(self) -> Orientation {
        match self {
            ExpandDirection::Vertical => Orientation::Vertical,
            ExpandDirection::Horizontal => Orientation::Horizontal,
        }
    }

    fn panel_container_orientation(self) -> Orientation {
        match self {
            ExpandDirection::Vertical => Orientation::Horizontal,
            ExpandDirection::Horizontal => Orientation::Vertical,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ResizeEdges {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl ResizeEdges {
    fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }

    fn cursor_name(self) -> Option<&'static str> {
        match (self.top, self.bottom, self.left, self.right) {
            (true, false, true, false) => Some("nw-resize"),
            (true, false, false, true) => Some("ne-resize"),
            (false, true, true, false) => Some("sw-resize"),
            (false, true, false, true) => Some("se-resize"),
            (true, false, false, false) => Some("n-resize"),
            (false, true, false, false) => Some("s-resize"),
            (false, false, true, false) => Some("w-resize"),
            (false, false, false, true) => Some("e-resize"),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct MockMessage {
    sender: String,
    text: String,
    time: String,
    outgoing: bool,
}

#[derive(Clone)]
struct ChatSession {
    id: String,
    contact_name: String,
    initials: String,
    service_name: String,
    service_badge: String,
    service_css_class: String,
    unread_count: u32,
    dismissed: bool,
    messages: Vec<MockMessage>,
}

struct PersistedConfig {
    x: i32,
    y: i32,
    panel_w: i32,
    panel_h: i32,
    direction: ExpandDirection,
    use_overlay_layer: bool,
}

impl PersistedConfig {
    fn config_path() -> PathBuf {
        let base = env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".config")
            });
        base.join("burbujas").join("fase1_state.conf")
    }

    fn load() -> Self {
        let mut cfg = PersistedConfig {
            x: 48,
            y: 140,
            panel_w: DEFAULT_PANEL_W,
            panel_h: DEFAULT_PANEL_H,
            direction: ExpandDirection::Vertical,
            use_overlay_layer: true,
        };

        let path = Self::config_path();
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let parts: Vec<&str> = line.split('=').collect();
                if parts.len() != 2 {
                    continue;
                }
                let key = parts[0].trim();
                let val = parts[1].trim();
                match key {
                    "pos" => {
                        let coords: Vec<&str> = val.split(',').collect();
                        if coords.len() == 2 {
                            if let (Ok(x), Ok(y)) =
                                (coords[0].parse::<i32>(), coords[1].parse::<i32>())
                            {
                                cfg.x = x.max(0);
                                cfg.y = y.max(0);
                            }
                        }
                    }
                    "panel_size" => {
                        let dims: Vec<&str> = val.split(',').collect();
                        if dims.len() == 2 {
                            if let (Ok(w), Ok(h)) = (dims[0].parse::<i32>(), dims[1].parse::<i32>())
                            {
                                cfg.panel_w = w.clamp(MIN_PANEL_W, MAX_PANEL_W);
                                cfg.panel_h = h.clamp(MIN_PANEL_H, MAX_PANEL_H);
                            }
                        }
                    }
                    "direction" => {
                        cfg.direction = ExpandDirection::from_str(val);
                    }
                    "layer" => {
                        cfg.use_overlay_layer = val != "top";
                    }
                    _ => {}
                }
            }
        }
        cfg
    }

    fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let content = format!(
            "# Configuración guardada de Burbujas (Fase 1)\npos={},{}\npanel_size={},{}\ndirection={}\nlayer={}\n",
            self.x,
            self.y,
            self.panel_w,
            self.panel_h,
            self.direction.as_str(),
            if self.use_overlay_layer {
                "overlay"
            } else {
                "top"
            }
        );
        let _ = fs::write(path, content);
    }
}

struct ChatBubbleWidgets {
    overlay: Overlay,
    unread_badge: Label,
}

fn main() -> glib::ExitCode {
    let app = Application::builder().application_id(APP_ID).build();

    app.connect_startup(|_| {
        load_css();
    });

    app.connect_activate(build_ui);
    app.run()
}

fn load_css() {
    let provider = CssProvider::new();
    provider.load_from_data(
        r#"
        window.bubble-surface,
        window.control-surface {
            background-color: transparent;
        }

        .master-bubble {
            border-radius: 999px;
            background: linear-gradient(145deg, #cba6f7, #89b4fa);
            color: #11111b;
            font-weight: 900;
            font-size: 24px;
            box-shadow: 0 4px 12px rgba(0, 0, 0, 0.45);
        }

        .master-bubble:hover {
            background: linear-gradient(145deg, #d8b9ff, #a3c6ff);
        }

        .chat-bubble-btn {
            border-radius: 999px;
            color: #ffffff;
            font-weight: 800;
            font-size: 15px;
            box-shadow: 0 3px 8px rgba(0, 0, 0, 0.4);
            border: none;
            padding: 0;
        }

        .chat-bubble-btn:hover {
            opacity: 0.92;
        }

        .chat-bubble-active {
            box-shadow: 0 0 0 3px #f9e2af;
        }

        .service-whatsapp {
            background: linear-gradient(145deg, #25D366, #128C7E);
        }

        .service-telegram {
            background: linear-gradient(145deg, #2AABEE, #229ED9);
        }

        .service-signal {
            background: linear-gradient(145deg, #3A76F0, #2C5CC5);
        }

        .service-badge {
            min-width: 18px;
            min-height: 18px;
            border-radius: 999px;
            font-size: 10px;
            font-weight: 800;
            color: #ffffff;
            background-color: #11111b;
            padding: 0 4px;
        }

        .unread-badge {
            min-width: 20px;
            min-height: 20px;
            border-radius: 999px;
            background-color: #ff3b30;
            color: #ffffff;
            font-size: 11px;
            font-weight: 800;
            padding: 0 5px;
        }

        .chat-panel {
            background-color: #1e1e2e;
            color: #cdd6f4;
            border-radius: 16px;
            border: 1px solid rgba(255, 255, 255, 0.12);
            box-shadow: 0 8px 20px rgba(0, 0, 0, 0.55);
        }

        .chat-header {
            padding-bottom: 8px;
            border-bottom: 1px solid rgba(255, 255, 255, 0.08);
        }

        .chat-title {
            font-weight: 700;
            font-size: 13px;
            color: #f5e0dc;
        }

        .chat-subtitle {
            font-size: 11px;
            color: #a6adc8;
        }

        .header-btn {
            min-width: 28px;
            min-height: 28px;
            padding: 2px 7px;
            border-radius: 8px;
            background-color: rgba(255, 255, 255, 0.08);
            color: #cdd6f4;
            border: none;
            font-size: 12px;
        }

        .header-btn:hover {
            background-color: rgba(255, 255, 255, 0.18);
        }

        .close-btn:hover {
            background-color: #f38ba8;
            color: #11111b;
        }

        .msg-incoming {
            background-color: #313244;
            color: #cdd6f4;
            border-radius: 12px 12px 12px 4px;
            padding: 7px 10px;
        }

        .msg-outgoing {
            background-color: #89b4fa;
            color: #11111b;
            border-radius: 12px 12px 4px 12px;
            padding: 7px 10px;
        }

        .msg-time {
            font-size: 10px;
            opacity: 0.7;
        }

        .chat-entry {
            background-color: #313244;
            color: #cdd6f4;
            border-radius: 10px;
            border: 1px solid rgba(255, 255, 255, 0.1);
            padding: 4px 8px;
        }

        .send-btn {
            background-color: #89b4fa;
            color: #11111b;
            font-weight: 700;
            border-radius: 10px;
            border: none;
            padding: 4px 10px;
        }

        .control-bar {
            background-color: rgba(30, 30, 46, 0.94);
            color: #cdd6f4;
            border-radius: 14px;
            border: 1px solid rgba(255, 255, 255, 0.15);
            padding: 8px 12px;
            box-shadow: 0 4px 14px rgba(0, 0, 0, 0.45);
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

/// Detecta qué bordes o esquinas del panel están bajo el cursor `(x, y)`
fn detect_resize_edges(x: f64, y: f64, width: i32, height: i32) -> ResizeEdges {
    let w = width as f64;
    let h = height as f64;
    ResizeEdges {
        left: (0.0..=RESIZE_BORDER_PX).contains(&x),
        right: x >= (w - RESIZE_BORDER_PX) && x <= w,
        top: (0.0..=RESIZE_BORDER_PX).contains(&y),
        bottom: y >= (h - RESIZE_BORDER_PX) && y <= h,
    }
}

/// Calcula los límites `(mon_left, mon_top, mon_right, mon_bottom)` en el espacio de márgenes
/// de la superficie `layer-shell` para configuraciones de 1 o múltiples monitores.
fn get_active_monitor_bounds(window: &ApplicationWindow, x: i32, y: i32) -> (i32, i32, i32, i32) {
    if let Some(display) = gdk::Display::default() {
        let mut base_w = 0;
        let mut base_h = 0;

        if let Some(surface) = window.surface() {
            if let Some(mon) = display.monitor_at_surface(&surface) {
                let g = mon.geometry();
                base_w = g.width();
                base_h = g.height();
            }
        }

        let monitors_model = display.monitors();
        let n = monitors_model.n_items();
        let mut monitor_sizes = Vec::new();

        for i in 0..n {
            if let Some(obj) = monitors_model.item(i) {
                if let Ok(mon) = obj.downcast::<gdk::Monitor>() {
                    let g = mon.geometry();
                    if g.width() > 0 && g.height() > 0 {
                        monitor_sizes.push((g.x(), g.y(), g.width(), g.height()));
                    }
                }
            }
        }

        monitor_sizes.sort_by_key(|&(mx, _, _, _)| mx);

        if base_w <= 0 || base_h <= 0 {
            if let Some(&(_, _, mw, mh)) = monitor_sizes.first() {
                base_w = mw;
                base_h = mh;
            } else {
                base_w = 1920;
                base_h = 1080;
            }
        }

        if x < base_w && y < base_h {
            return (0, 0, base_w, base_h);
        }

        let mut accum_x = 0;
        for &(_, _, mw, mh) in &monitor_sizes {
            if x >= accum_x && x < accum_x + mw {
                let screen_idx_y = (y.max(0)) / mh.max(600);
                let top = screen_idx_y * mh;
                return (accum_x, top, accum_x + mw, top + mh);
            }
            accum_x += mw;
        }

        let idx_x = (x.max(0)) / base_w;
        let idx_y = (y.max(0)) / base_h;
        let left = idx_x * base_w;
        let top = idx_y * base_h;
        return (left, top, left + base_w, top + base_h);
    }

    (0, 0, 1920, 1080)
}

fn initial_mock_sessions() -> Vec<ChatSession> {
    vec![
        ChatSession {
            id: "whatsapp_carlos".to_string(),
            contact_name: "Carlos (Cliente)".to_string(),
            initials: "CC".to_string(),
            service_name: "WhatsApp Business".to_string(),
            service_badge: "W".to_string(),
            service_css_class: "service-whatsapp".to_string(),
            unread_count: 2,
            dismissed: false,
            messages: vec![
                MockMessage {
                    sender: "Carlos".to_string(),
                    text: "Hola, ¿pudiste revisar la cotización del servidor?".to_string(),
                    time: "10:14".to_string(),
                    outgoing: false,
                },
                MockMessage {
                    sender: "Tú".to_string(),
                    text: "¡Hola Carlos! Sí, te paso los detalles en 5 minutos.".to_string(),
                    time: "10:15".to_string(),
                    outgoing: true,
                },
                MockMessage {
                    sender: "Carlos".to_string(),
                    text: "Perfecto, quedo atento para aprobarlo hoy mismo.".to_string(),
                    time: "10:16".to_string(),
                    outgoing: false,
                },
            ],
        },
        ChatSession {
            id: "telegram_fedora".to_string(),
            contact_name: "Comunidad Fedora & Rust".to_string(),
            initials: "FR".to_string(),
            service_name: "Telegram".to_string(),
            service_badge: "T".to_string(),
            service_css_class: "service-telegram".to_string(),
            unread_count: 4,
            dismissed: false,
            messages: vec![
                MockMessage {
                    sender: "Elena".to_string(),
                    text: "Acerca el cursor a cualquier esquina o borde de la ventana del chat y verás cómo cambia el puntero para estirarla."
                        .to_string(),
                    time: "11:02".to_string(),
                    outgoing: false,
                },
                MockMessage {
                    sender: "Marco".to_string(),
                    text: "Funciona igual desde la esquina izquierda cuando la burbuja está a la derecha de la pantalla."
                        .to_string(),
                    time: "11:04".to_string(),
                    outgoing: false,
                },
            ],
        },
        ChatSession {
            id: "signal_laura".to_string(),
            contact_name: "Laura (Círculo personal)".to_string(),
            initials: "LP".to_string(),
            service_name: "Signal".to_string(),
            service_badge: "S".to_string(),
            service_css_class: "service-signal".to_string(),
            unread_count: 1,
            dismissed: false,
            messages: vec![MockMessage {
                sender: "Laura".to_string(),
                text: "¿Nos vemos esta noche para cenar?".to_string(),
                time: "18:30".to_string(),
                outgoing: false,
            }],
        },
    ]
}

fn build_ui(app: &Application) {
    let config = Rc::new(RefCell::new(PersistedConfig::load()));
    let sessions = Rc::new(RefCell::new(initial_mock_sessions()));
    let active_chat_idx: Rc<RefCell<Option<usize>>> = Rc::new(RefCell::new(None));

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Burbujas")
        .decorated(false)
        .resizable(false)
        .build();
    window.add_css_class("bubble-surface");

    window.init_layer_shell();
    window.set_namespace(Some("burbujas-main"));

    let (init_dir, init_x, init_y, init_w, init_h) = {
        let cfg = config.borrow();
        window.set_layer(if cfg.use_overlay_layer {
            Layer::Overlay
        } else {
            Layer::Top
        });
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, false);
        window.set_anchor(Edge::Bottom, false);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_margin(Edge::Left, cfg.x);
        window.set_margin(Edge::Top, cfg.y);
        (cfg.direction, cfg.x, cfg.y, cfg.panel_w, cfg.panel_h)
    };

    let root_box = GtkBox::new(init_dir.panel_container_orientation(), ROOT_SPACING);
    root_box.set_halign(Align::Start);
    root_box.set_valign(Align::Start);

    let dock_box = GtkBox::new(init_dir.strip_orientation(), DOCK_SPACING);
    dock_box.set_halign(Align::Start);
    dock_box.set_valign(Align::Start);

    // --- 1. BURBUJA MAESTRA (64x64 EXACTOS) ---
    let master_overlay = Overlay::new();
    master_overlay.set_size_request(MASTER_SIZE, MASTER_SIZE);
    master_overlay.set_halign(Align::Start);
    master_overlay.set_valign(Align::Start);
    master_overlay.set_tooltip_text(Some(
        "Burbuja principal: arrastra cuando esté cerrada · clic para desplegar/ocultar chats",
    ));

    let master_circle = GtkBox::new(Orientation::Vertical, 0);
    master_circle.set_size_request(MASTER_SIZE, MASTER_SIZE);
    master_circle.add_css_class("master-bubble");

    let logo_lbl = Label::new(Some("🫧"));
    logo_lbl.set_halign(Align::Center);
    logo_lbl.set_valign(Align::Center);
    logo_lbl.set_vexpand(true);
    master_circle.append(&logo_lbl);
    master_overlay.set_child(Some(&master_circle));

    let master_unread_badge = Label::new(None);
    master_unread_badge.add_css_class("unread-badge");
    master_unread_badge.set_halign(Align::End);
    master_unread_badge.set_valign(Align::Start);
    master_overlay.add_overlay(&master_unread_badge);

    // --- 2. TIRA DESPLEGABLE DE BURBUJAS DE CHATS ---
    let strip_box = GtkBox::new(init_dir.strip_orientation(), STRIP_SPACING);
    strip_box.set_halign(Align::Center);
    strip_box.set_valign(Align::Center);
    strip_box.set_visible(false);

    // --- 3. PANEL COMPACTO DE CONVERSACIÓN (REDIMENSIONABLE POR BORDES/ESQUINAS) ---
    let panel_box = GtkBox::new(Orientation::Vertical, 0);
    panel_box.add_css_class("chat-panel");
    panel_box.set_size_request(init_w, init_h);
    panel_box.set_halign(Align::Start);
    panel_box.set_valign(Align::Start);
    panel_box.set_visible(false);

    let panel_inner = GtkBox::new(Orientation::Vertical, 8);
    panel_inner.set_margin_top(10);
    panel_inner.set_margin_bottom(10);
    panel_inner.set_margin_start(10);
    panel_inner.set_margin_end(10);
    panel_inner.set_vexpand(true);
    panel_inner.set_hexpand(true);

    // Cabecera limpia: solo título + Minimizar (—), Maximizar a Modo Ventana (□) y Cerrar (✕)
    let header_box = GtkBox::new(Orientation::Horizontal, 6);
    header_box.add_css_class("chat-header");

    let title_box = GtkBox::new(Orientation::Vertical, 2);
    title_box.set_hexpand(true);

    let chat_title_lbl = Label::new(Some("Chat"));
    chat_title_lbl.add_css_class("chat-title");
    chat_title_lbl.set_halign(Align::Start);
    chat_title_lbl.set_ellipsize(EllipsizeMode::End);
    chat_title_lbl.set_max_width_chars((init_w / 14).max(16));

    let chat_srv_lbl = Label::new(Some("Servicio"));
    chat_srv_lbl.add_css_class("chat-subtitle");
    chat_srv_lbl.set_halign(Align::Start);
    chat_srv_lbl.set_ellipsize(EllipsizeMode::End);
    chat_srv_lbl.set_max_width_chars((init_w / 12).max(18));

    title_box.append(&chat_title_lbl);
    title_box.append(&chat_srv_lbl);

    let minimize_panel_btn = Button::with_label("—");
    minimize_panel_btn.add_css_class("header-btn");
    minimize_panel_btn.set_tooltip_text(Some("Minimizar conversación (deja la burbuja visible)"));

    let maximize_mode_btn = Button::with_label("□");
    maximize_mode_btn.add_css_class("header-btn");
    maximize_mode_btn.set_tooltip_text(Some("Maximizar: pasar a Modo Ventana (Fase 2)"));

    let close_chat_btn = Button::with_label("✕");
    close_chat_btn.add_css_class("header-btn");
    close_chat_btn.add_css_class("close-btn");
    close_chat_btn.set_tooltip_text(Some(
        "Cerrar burbuja de este chat hasta que llegue un mensaje nuevo",
    ));

    header_box.append(&title_box);
    header_box.append(&minimize_panel_btn);
    header_box.append(&maximize_mode_btn);
    header_box.append(&close_chat_btn);

    let messages_box = GtkBox::new(Orientation::Vertical, 6);
    messages_box.set_vexpand(true);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .child(&messages_box)
        .build();

    let input_box = GtkBox::new(Orientation::Horizontal, 6);
    let entry = Entry::builder()
        .placeholder_text("Escribe un mensaje...")
        .hexpand(true)
        .width_chars(12)
        .build();
    entry.add_css_class("chat-entry");

    let send_btn = Button::with_label("Enviar");
    send_btn.add_css_class("send-btn");
    input_box.append(&entry);
    input_box.append(&send_btn);

    panel_inner.append(&header_box);
    panel_inner.append(&scroll);
    panel_inner.append(&input_box);
    panel_box.append(&panel_inner);

    let bubble_widgets: Rc<RefCell<Vec<ChatBubbleWidgets>>> = Rc::new(RefCell::new(Vec::new()));
    let bubble_buttons: Rc<RefCell<Vec<Button>>> = Rc::new(RefCell::new(Vec::new()));

    let cur_x = Rc::new(RefCell::new(init_x));
    let cur_y = Rc::new(RefCell::new(init_y));
    let cur_panel_w = Rc::new(RefCell::new(init_w));
    let cur_panel_h = Rc::new(RefCell::new(init_h));
    let applied_win_left = Rc::new(RefCell::new(init_x));
    let applied_win_top = Rc::new(RefCell::new(init_y));

    // Función central que posiciona y mantiene el panel dentro del monitor actual
    let sync_layout_and_margins = {
        let window = window.clone();
        let root_box = root_box.clone();
        let dock_box = dock_box.clone();
        let master_overlay = master_overlay.clone();
        let strip_box = strip_box.clone();
        let panel_box = panel_box.clone();
        let config = Rc::clone(&config);
        let cur_x = Rc::clone(&cur_x);
        let cur_y = Rc::clone(&cur_y);
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let cur_panel_h = Rc::clone(&cur_panel_h);
        let applied_win_left = Rc::clone(&applied_win_left);
        let applied_win_top = Rc::clone(&applied_win_top);

        move || {
            let mut x = *cur_x.borrow();
            let mut y = *cur_y.borrow();
            let panel_w = *cur_panel_w.borrow();
            let panel_h = *cur_panel_h.borrow();
            let dir = config.borrow().direction;

            let (mon_left, mon_top, mon_right, mon_bottom) =
                get_active_monitor_bounds(&window, x, y);

            x = x.clamp(
                mon_left + EDGE_SAFETY_MARGIN,
                (mon_right - MASTER_SIZE - EDGE_SAFETY_MARGIN).max(mon_left),
            );
            y = y.clamp(
                mon_top + EDGE_SAFETY_MARGIN,
                (mon_bottom - MASTER_SIZE - EDGE_SAFETY_MARGIN).max(mon_top),
            );
            *cur_x.borrow_mut() = x;
            *cur_y.borrow_mut() = y;

            panel_box.set_size_request(panel_w, panel_h);
            dock_box.set_orientation(dir.strip_orientation());
            strip_box.set_orientation(dir.strip_orientation());
            root_box.set_orientation(dir.panel_container_orientation());

            let strip_visible = strip_box.is_visible();
            let panel_visible = panel_box.is_visible();

            if !strip_visible {
                dock_box.reorder_child_after(&master_overlay, None::<&Widget>);
                root_box.reorder_child_after(&dock_box, None::<&Widget>);
                dock_box.set_halign(Align::Start);
                dock_box.set_valign(Align::Start);
                panel_box.set_halign(Align::Start);
                panel_box.set_valign(Align::Start);
                window.set_margin(Edge::Left, x);
                window.set_margin(Edge::Top, y);
                *applied_win_left.borrow_mut() = x;
                *applied_win_top.borrow_mut() = y;
                window.set_default_size(1, 1);
                return;
            }

            let (_, nat_strip_w, _, _) = strip_box.measure(Orientation::Horizontal, -1);
            let (_, nat_strip_h, _, _) = strip_box.measure(Orientation::Vertical, -1);
            let (_, nat_panel_w, _, _) = panel_box.measure(Orientation::Horizontal, -1);
            let (_, nat_panel_h, _, _) = panel_box.measure(Orientation::Vertical, -1);

            let actual_panel_w = if panel_visible {
                nat_panel_w.max(panel_w)
            } else {
                panel_w
            };
            let actual_panel_h = if panel_visible {
                nat_panel_h.max(panel_h)
            } else {
                panel_h
            };

            let dock_extra_w = if nat_strip_w > 0 {
                DOCK_SPACING + nat_strip_w
            } else {
                0
            };
            let dock_extra_h = if nat_strip_h > 0 {
                DOCK_SPACING + nat_strip_h
            } else {
                0
            };

            let needed_right = match dir {
                ExpandDirection::Vertical => MASTER_SIZE + ROOT_SPACING + actual_panel_w,
                ExpandDirection::Horizontal => (MASTER_SIZE + dock_extra_w).max(actual_panel_w),
            };
            let needed_down = match dir {
                ExpandDirection::Vertical => (MASTER_SIZE + dock_extra_h).max(actual_panel_h),
                ExpandDirection::Horizontal => MASTER_SIZE + ROOT_SPACING + actual_panel_h,
            };

            let open_left = x + needed_right > mon_right - EDGE_SAFETY_MARGIN;
            let open_upward = y + needed_down > mon_bottom - EDGE_SAFETY_MARGIN;

            let mut offset_left = 0;
            let mut offset_top = 0;

            match dir {
                ExpandDirection::Vertical => {
                    if open_upward {
                        dock_box.reorder_child_after(&strip_box, None::<&Widget>);
                        dock_box.set_valign(Align::End);
                        panel_box.set_valign(Align::End);
                        let total_h = if panel_visible {
                            (MASTER_SIZE + dock_extra_h).max(actual_panel_h)
                        } else {
                            MASTER_SIZE + dock_extra_h
                        };
                        offset_top = (total_h - MASTER_SIZE).max(0);
                    } else {
                        dock_box.reorder_child_after(&master_overlay, None::<&Widget>);
                        dock_box.set_valign(Align::Start);
                        panel_box.set_valign(Align::Start);
                    }
                    dock_box.set_halign(Align::Center);
                    panel_box.set_halign(Align::Start);

                    if open_left {
                        root_box.reorder_child_after(&panel_box, None::<&Widget>);
                        if panel_visible {
                            offset_left = actual_panel_w + ROOT_SPACING;
                        }
                    } else {
                        root_box.reorder_child_after(&dock_box, None::<&Widget>);
                    }
                }
                ExpandDirection::Horizontal => {
                    if open_left {
                        dock_box.reorder_child_after(&strip_box, None::<&Widget>);
                        dock_box.set_halign(Align::End);
                        panel_box.set_halign(Align::End);
                        let total_w = if panel_visible {
                            (MASTER_SIZE + dock_extra_w).max(actual_panel_w)
                        } else {
                            MASTER_SIZE + dock_extra_w
                        };
                        offset_left = (total_w - MASTER_SIZE).max(0);
                    } else {
                        dock_box.reorder_child_after(&master_overlay, None::<&Widget>);
                        dock_box.set_halign(Align::Start);
                        panel_box.set_halign(Align::Start);
                    }
                    dock_box.set_valign(Align::Center);

                    if open_upward {
                        root_box.reorder_child_after(&panel_box, None::<&Widget>);
                        if panel_visible {
                            offset_top = actual_panel_h + ROOT_SPACING;
                        }
                    } else {
                        root_box.reorder_child_after(&dock_box, None::<&Widget>);
                    }
                }
            }

            let (_, total_root_w, _, _) = root_box.measure(Orientation::Horizontal, -1);
            let (_, total_root_h, _, _) = root_box.measure(Orientation::Vertical, -1);

            let max_left = (mon_right - total_root_w - EDGE_SAFETY_MARGIN).max(mon_left);
            let max_top = (mon_bottom - total_root_h - EDGE_SAFETY_MARGIN).max(mon_top);

            let target_left = (x - offset_left).clamp(mon_left + EDGE_SAFETY_MARGIN, max_left);
            let target_top = (y - offset_top).clamp(mon_top + EDGE_SAFETY_MARGIN, max_top);

            window.set_margin(Edge::Left, target_left);
            window.set_margin(Edge::Top, target_top);
            *applied_win_left.borrow_mut() = target_left;
            *applied_win_top.borrow_mut() = target_top;
            window.set_default_size(1, 1);
        }
    };

    let update_master_badge = {
        let sessions = Rc::clone(&sessions);
        let master_unread_badge = master_unread_badge.clone();
        move || {
            let total: u32 = sessions
                .borrow()
                .iter()
                .filter(|s| !s.dismissed)
                .map(|s| s.unread_count)
                .sum();
            if total > 0 {
                master_unread_badge.set_label(&total.to_string());
                master_unread_badge.set_visible(true);
            } else {
                master_unread_badge.set_visible(false);
            }
        }
    };

    let render_active_chat = {
        let sessions = Rc::clone(&sessions);
        let chat_title_lbl = chat_title_lbl.clone();
        let chat_srv_lbl = chat_srv_lbl.clone();
        let messages_box = messages_box.clone();
        let scroll = scroll.clone();
        let bubble_buttons = Rc::clone(&bubble_buttons);
        let cur_panel_w = Rc::clone(&cur_panel_w);
        move |idx: usize| {
            while let Some(child) = messages_box.first_child() {
                messages_box.remove(&child);
            }
            let w = *cur_panel_w.borrow();
            chat_title_lbl.set_max_width_chars((w / 14).max(16));
            chat_srv_lbl.set_max_width_chars((w / 12).max(18));

            let sessions_ref = sessions.borrow();
            if let Some(session) = sessions_ref.get(idx) {
                chat_title_lbl.set_label(&session.contact_name);
                chat_srv_lbl.set_label(&format!("{} · ID: {}", session.service_name, session.id));
                for msg in &session.messages {
                    append_message_widget(&messages_box, msg, w);
                }
            }
            for (i, btn) in bubble_buttons.borrow().iter().enumerate() {
                if i == idx {
                    btn.add_css_class("chat-bubble-active");
                } else {
                    btn.remove_css_class("chat-bubble-active");
                }
            }
            let adj = scroll.vadjustment();
            adj.set_value(adj.upper());
        }
    };

    // --- 4. CAMBIO DE CURSOR Y REDIMENSIONAMIENTO NATIVO POR ESQUINAS Y BORDES ---
    let motion_controller = EventControllerMotion::new();
    {
        let panel_box = panel_box.clone();
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let cur_panel_h = Rc::clone(&cur_panel_h);
        motion_controller.connect_motion(move |_, x, y| {
            let w = panel_box.width().max(*cur_panel_w.borrow());
            let h = panel_box.height().max(*cur_panel_h.borrow());
            let edges = detect_resize_edges(x, y, w, h);
            panel_box.set_cursor_from_name(edges.cursor_name());
        });
    }
    {
        let panel_box = panel_box.clone();
        motion_controller.connect_leave(move |_| {
            panel_box.set_cursor_from_name(None);
        });
    }
    panel_box.add_controller(motion_controller);

    let resize_gesture = GestureDrag::new();
    let active_edges = Rc::new(RefCell::new(ResizeEdges::default()));
    let resize_start_w = Rc::new(RefCell::new(init_w));
    let resize_start_h = Rc::new(RefCell::new(init_h));
    let resize_start_win_left = Rc::new(RefCell::new(init_x));
    let resize_start_win_top = Rc::new(RefCell::new(init_y));

    {
        let panel_box = panel_box.clone();
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let cur_panel_h = Rc::clone(&cur_panel_h);
        let applied_win_left = Rc::clone(&applied_win_left);
        let applied_win_top = Rc::clone(&applied_win_top);
        let active_edges = Rc::clone(&active_edges);
        let resize_start_w = Rc::clone(&resize_start_w);
        let resize_start_h = Rc::clone(&resize_start_h);
        let resize_start_win_left = Rc::clone(&resize_start_win_left);
        let resize_start_win_top = Rc::clone(&resize_start_win_top);

        resize_gesture.connect_drag_begin(move |_, start_x, start_y| {
            let w = panel_box.width().max(*cur_panel_w.borrow());
            let h = panel_box.height().max(*cur_panel_h.borrow());
            let edges = detect_resize_edges(start_x, start_y, w, h);
            *active_edges.borrow_mut() = edges;
            if edges.any() {
                *resize_start_w.borrow_mut() = *cur_panel_w.borrow();
                *resize_start_h.borrow_mut() = *cur_panel_h.borrow();
                *resize_start_win_left.borrow_mut() = *applied_win_left.borrow();
                *resize_start_win_top.borrow_mut() = *applied_win_top.borrow();
            }
        });
    }

    {
        let active_edges = Rc::clone(&active_edges);
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let cur_panel_h = Rc::clone(&cur_panel_h);
        let applied_win_left = Rc::clone(&applied_win_left);
        let applied_win_top = Rc::clone(&applied_win_top);
        let resize_start_w = Rc::clone(&resize_start_w);
        let resize_start_h = Rc::clone(&resize_start_h);
        let resize_start_win_left = Rc::clone(&resize_start_win_left);
        let resize_start_win_top = Rc::clone(&resize_start_win_top);
        let sync_layout = sync_layout_and_margins.clone();

        resize_gesture.connect_drag_update(move |_, offset_x, offset_y| {
            let edges = *active_edges.borrow();
            if !edges.any() {
                return;
            }

            // Desplazamiento real del ratón en coordenadas de pantalla:
            // compensa automáticamente si la ventana se desplazó hacia la izquierda/arriba
            let screen_dx = (*applied_win_left.borrow() - *resize_start_win_left.borrow())
                + offset_x.round() as i32;
            let screen_dy = (*applied_win_top.borrow() - *resize_start_win_top.borrow())
                + offset_y.round() as i32;

            let mut new_w = *resize_start_w.borrow();
            let mut new_h = *resize_start_h.borrow();

            if edges.right {
                new_w += screen_dx;
            } else if edges.left {
                new_w -= screen_dx;
            }

            if edges.bottom {
                new_h += screen_dy;
            } else if edges.top {
                new_h -= screen_dy;
            }

            new_w = new_w.clamp(MIN_PANEL_W, MAX_PANEL_W);
            new_h = new_h.clamp(MIN_PANEL_H, MAX_PANEL_H);

            if new_w != *cur_panel_w.borrow() || new_h != *cur_panel_h.borrow() {
                *cur_panel_w.borrow_mut() = new_w;
                *cur_panel_h.borrow_mut() = new_h;
                sync_layout();
            }
        });
    }

    {
        let active_edges = Rc::clone(&active_edges);
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let cur_panel_h = Rc::clone(&cur_panel_h);
        let config = Rc::clone(&config);
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let render_active_chat = render_active_chat.clone();
        let sync_layout = sync_layout_and_margins.clone();

        resize_gesture.connect_drag_end(move |_, _, _| {
            let edges = *active_edges.borrow();
            if edges.any() {
                *active_edges.borrow_mut() = ResizeEdges::default();
                let w = *cur_panel_w.borrow();
                let h = *cur_panel_h.borrow();
                if let Some(idx) = *active_chat_idx.borrow() {
                    render_active_chat(idx);
                }
                sync_layout();
                let mut cfg = config.borrow_mut();
                cfg.panel_w = w;
                cfg.panel_h = h;
                cfg.save();
            }
        });
    }

    panel_box.add_controller(resize_gesture);

    // --- 5. BURBUJAS DE CADA SESIÓN DE CHAT ---
    let num_sessions = sessions.borrow().len();
    for idx in 0..num_sessions {
        let (initials, srv_badge, srv_class, contact_name, unread) = {
            let s = &sessions.borrow()[idx];
            (
                s.initials.clone(),
                s.service_badge.clone(),
                s.service_css_class.clone(),
                s.contact_name.clone(),
                s.unread_count,
            )
        };

        let item_overlay = Overlay::new();
        item_overlay.set_size_request(CHAT_BUBBLE_SIZE, CHAT_BUBBLE_SIZE);
        item_overlay.set_halign(Align::Center);
        item_overlay.set_valign(Align::Center);
        item_overlay.set_tooltip_text(Some(&contact_name));

        let chat_btn = Button::with_label(&initials);
        chat_btn.set_size_request(CHAT_BUBBLE_SIZE, CHAT_BUBBLE_SIZE);
        chat_btn.add_css_class("chat-bubble-btn");
        chat_btn.add_css_class(&srv_class);
        item_overlay.set_child(Some(&chat_btn));

        let badge_srv = Label::new(Some(&srv_badge));
        badge_srv.add_css_class("service-badge");
        badge_srv.set_halign(Align::End);
        badge_srv.set_valign(Align::End);
        badge_srv.set_can_target(false);
        item_overlay.add_overlay(&badge_srv);

        let badge_unread = Label::new(Some(&unread.to_string()));
        badge_unread.add_css_class("unread-badge");
        badge_unread.set_halign(Align::End);
        badge_unread.set_valign(Align::Start);
        badge_unread.set_visible(unread > 0);
        badge_unread.set_can_target(false);
        item_overlay.add_overlay(&badge_unread);

        {
            let active_chat_idx = Rc::clone(&active_chat_idx);
            let sessions = Rc::clone(&sessions);
            let panel_box = panel_box.clone();
            let window = window.clone();
            let entry = entry.clone();
            let badge_unread = badge_unread.clone();
            let update_master_badge = update_master_badge.clone();
            let render_active_chat = render_active_chat.clone();
            let bubble_buttons = Rc::clone(&bubble_buttons);
            let sync_layout = sync_layout_and_margins.clone();

            chat_btn.connect_clicked(move |_| {
                let current = *active_chat_idx.borrow();
                if current == Some(idx) && panel_box.is_visible() {
                    panel_box.set_visible(false);
                    *active_chat_idx.borrow_mut() = None;
                    for btn in bubble_buttons.borrow().iter() {
                        btn.remove_css_class("chat-bubble-active");
                    }
                    window.set_keyboard_mode(KeyboardMode::None);
                    sync_layout();
                } else {
                    *active_chat_idx.borrow_mut() = Some(idx);
                    sessions.borrow_mut()[idx].unread_count = 0;
                    badge_unread.set_visible(false);
                    update_master_badge();
                    render_active_chat(idx);
                    panel_box.set_visible(true);
                    sync_layout();
                    window.set_keyboard_mode(KeyboardMode::OnDemand);
                    entry.grab_focus();
                }
            });
        }

        strip_box.append(&item_overlay);
        bubble_buttons.borrow_mut().push(chat_btn);
        bubble_widgets.borrow_mut().push(ChatBubbleWidgets {
            overlay: item_overlay,
            unread_badge: badge_unread,
        });
    }

    update_master_badge();

    dock_box.append(&master_overlay);
    dock_box.append(&strip_box);
    root_box.append(&dock_box);
    root_box.append(&panel_box);
    window.set_child(Some(&root_box));

    // --- 6. ARRASTRE (SOLO CUANDO ESTÁ CERRADA) Y CLIC EN LA BURBUJA MAESTRA ---
    let drag_gesture = GestureDrag::new();
    let drag_distance = Rc::new(RefCell::new(0.0_f64));
    let can_drag = Rc::new(RefCell::new(true));

    {
        let drag_distance = Rc::clone(&drag_distance);
        let can_drag = Rc::clone(&can_drag);
        let strip_box = strip_box.clone();
        drag_gesture.connect_drag_begin(move |_, _, _| {
            *drag_distance.borrow_mut() = 0.0;
            *can_drag.borrow_mut() = !strip_box.is_visible();
        });
    }

    {
        let window = window.clone();
        let cur_x = Rc::clone(&cur_x);
        let cur_y = Rc::clone(&cur_y);
        let applied_win_left = Rc::clone(&applied_win_left);
        let applied_win_top = Rc::clone(&applied_win_top);
        let drag_distance = Rc::clone(&drag_distance);
        let can_drag = Rc::clone(&can_drag);

        drag_gesture.connect_drag_update(move |_, offset_x, offset_y| {
            *drag_distance.borrow_mut() += offset_x.hypot(offset_y);

            if !*can_drag.borrow() {
                return;
            }

            let dx = offset_x.round() as i32;
            let dy = offset_y.round() as i32;
            if dx != 0 || dy != 0 {
                let new_x = (*cur_x.borrow() + dx).max(0);
                let new_y = (*cur_y.borrow() + dy).max(0);
                *cur_x.borrow_mut() = new_x;
                *cur_y.borrow_mut() = new_y;
                *applied_win_left.borrow_mut() = new_x;
                *applied_win_top.borrow_mut() = new_y;
                window.set_margin(Edge::Left, new_x);
                window.set_margin(Edge::Top, new_y);
            }
        });
    }

    {
        let window = window.clone();
        let strip_box = strip_box.clone();
        let panel_box = panel_box.clone();
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let bubble_buttons = Rc::clone(&bubble_buttons);
        let config = Rc::clone(&config);
        let cur_x = Rc::clone(&cur_x);
        let cur_y = Rc::clone(&cur_y);
        let drag_distance = Rc::clone(&drag_distance);
        let can_drag = Rc::clone(&can_drag);
        let sync_layout = sync_layout_and_margins.clone();

        drag_gesture.connect_drag_end(move |_, _, _| {
            let dist = *drag_distance.borrow();
            if dist < 6.0 {
                let expand = !strip_box.is_visible();
                strip_box.set_visible(expand);
                if !expand {
                    panel_box.set_visible(false);
                    *active_chat_idx.borrow_mut() = None;
                    for btn in bubble_buttons.borrow().iter() {
                        btn.remove_css_class("chat-bubble-active");
                    }
                    window.set_keyboard_mode(KeyboardMode::None);
                }
                sync_layout();
            } else if *can_drag.borrow() {
                sync_layout();
                let mut cfg = config.borrow_mut();
                cfg.x = *cur_x.borrow();
                cfg.y = *cur_y.borrow();
                cfg.save();
            }
        });
    }

    master_overlay.add_controller(drag_gesture);

    // --- 7. ACCIONES DEL PANEL (MINIMIZAR, MAXIMIZAR A MODO VENTANA, CERRAR, ENVIAR) ---
    let toggle_direction_action = {
        let config = Rc::clone(&config);
        let sync_layout = sync_layout_and_margins.clone();
        move || {
            {
                let mut cfg = config.borrow_mut();
                cfg.direction = match cfg.direction {
                    ExpandDirection::Vertical => ExpandDirection::Horizontal,
                    ExpandDirection::Horizontal => ExpandDirection::Vertical,
                };
                cfg.save();
            }
            sync_layout();
        }
    };

    {
        let panel_box = panel_box.clone();
        let window = window.clone();
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let bubble_buttons = Rc::clone(&bubble_buttons);
        let sync_layout = sync_layout_and_margins.clone();
        minimize_panel_btn.connect_clicked(move |_| {
            panel_box.set_visible(false);
            *active_chat_idx.borrow_mut() = None;
            for btn in bubble_buttons.borrow().iter() {
                btn.remove_css_class("chat-bubble-active");
            }
            window.set_keyboard_mode(KeyboardMode::None);
            sync_layout();
        });
    }

    {
        // En la Fase 2, este botón alternará directamente a la ventana de 3 columnas
        let chat_srv_lbl = chat_srv_lbl.clone();
        maximize_mode_btn.connect_clicked(move |_| {
            chat_srv_lbl.set_label("Modo Ventana (se conectará en Fase 2)");
        });
    }

    {
        let panel_box = panel_box.clone();
        let window = window.clone();
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let sessions = Rc::clone(&sessions);
        let bubble_widgets = Rc::clone(&bubble_widgets);
        let bubble_buttons = Rc::clone(&bubble_buttons);
        let update_master_badge = update_master_badge.clone();
        let sync_layout = sync_layout_and_margins.clone();

        close_chat_btn.connect_clicked(move |_| {
            if let Some(idx) = *active_chat_idx.borrow() {
                sessions.borrow_mut()[idx].dismissed = true;
                bubble_widgets.borrow()[idx].overlay.set_visible(false);
            }
            panel_box.set_visible(false);
            *active_chat_idx.borrow_mut() = None;
            for btn in bubble_buttons.borrow().iter() {
                btn.remove_css_class("chat-bubble-active");
            }
            update_master_badge();
            window.set_keyboard_mode(KeyboardMode::None);
            sync_layout();
        });
    }

    let send_action = {
        let entry = entry.clone();
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let sessions = Rc::clone(&sessions);
        let messages_box = messages_box.clone();
        let scroll = scroll.clone();
        let cur_panel_w = Rc::clone(&cur_panel_w);
        move || {
            let text = entry.text().trim().to_string();
            if !text.is_empty() {
                if let Some(idx) = *active_chat_idx.borrow() {
                    let msg = MockMessage {
                        sender: "Tú".to_string(),
                        text,
                        time: "Ahora".to_string(),
                        outgoing: true,
                    };
                    sessions.borrow_mut()[idx].messages.push(msg.clone());
                    append_message_widget(&messages_box, &msg, *cur_panel_w.borrow());
                    entry.set_text("");
                    let adj = scroll.vadjustment();
                    adj.set_value(adj.upper());
                }
            }
        }
    };

    {
        let send_action = send_action.clone();
        send_btn.connect_clicked(move |_| {
            send_action();
        });
    }

    {
        let send_action = send_action;
        entry.connect_activate(move |_| {
            send_action();
        });
    }

    window.present();

    // --- 8. BARRA INFERIOR DE SIMULACIÓN (FASE 1) ---
    create_control_bar(
        app,
        window,
        config,
        sessions,
        bubble_widgets,
        active_chat_idx,
        panel_box,
        messages_box,
        scroll,
        cur_panel_w,
        update_master_badge,
        toggle_direction_action,
        sync_layout_and_margins,
    );
}

fn append_message_widget(container: &GtkBox, msg: &MockMessage, panel_w: i32) {
    let row = GtkBox::new(Orientation::Vertical, 2);
    row.set_halign(if msg.outgoing {
        Align::End
    } else {
        Align::Start
    });

    let bubble = GtkBox::new(Orientation::Vertical, 2);
    bubble.add_css_class(if msg.outgoing {
        "msg-outgoing"
    } else {
        "msg-incoming"
    });

    let text_lbl = Label::new(Some(&msg.text));
    text_lbl.set_wrap(true);
    text_lbl.set_wrap_mode(WrapMode::WordChar);
    text_lbl.set_max_width_chars((panel_w / 11).max(24));
    text_lbl.set_halign(Align::Start);

    let time_lbl = Label::new(Some(&format!("{} · {}", msg.sender, msg.time)));
    time_lbl.add_css_class("msg-time");
    time_lbl.set_halign(Align::End);

    bubble.append(&text_lbl);
    bubble.append(&time_lbl);
    row.append(&bubble);
    container.append(&row);
}

#[allow(clippy::too_many_arguments)]
fn create_control_bar<F1, F2, F3>(
    app: &Application,
    main_window: ApplicationWindow,
    config: Rc<RefCell<PersistedConfig>>,
    sessions: Rc<RefCell<Vec<ChatSession>>>,
    bubble_widgets: Rc<RefCell<Vec<ChatBubbleWidgets>>>,
    active_chat_idx: Rc<RefCell<Option<usize>>>,
    panel_box: GtkBox,
    messages_box: GtkBox,
    scroll: ScrolledWindow,
    cur_panel_w: Rc<RefCell<i32>>,
    update_master_badge: F1,
    toggle_direction: F2,
    sync_layout: F3,
) where
    F1: Fn() + Clone + 'static,
    F2: Fn() + Clone + 'static,
    F3: Fn() + Clone + 'static,
{
    let bar_win = ApplicationWindow::builder()
        .application(app)
        .title("Burbujas - Simulador Fase 1")
        .decorated(false)
        .resizable(false)
        .build();
    bar_win.add_css_class("control-surface");

    bar_win.init_layer_shell();
    bar_win.set_namespace(Some("burbujas-control"));
    bar_win.set_layer(Layer::Top);
    bar_win.set_anchor(Edge::Bottom, true);
    bar_win.set_anchor(Edge::Right, true);
    bar_win.set_margin(Edge::Bottom, 16);
    bar_win.set_margin(Edge::Right, 16);
    bar_win.set_exclusive_zone(-1);
    bar_win.set_keyboard_mode(KeyboardMode::None);

    let bar_box = GtkBox::new(Orientation::Horizontal, 8);
    bar_box.add_css_class("control-bar");

    let title = Label::new(Some("🧪 Fase 1:"));
    bar_box.append(&title);

    let count = sessions.borrow().len();
    for idx in 0..count {
        let (srv_name, contact_name) = {
            let s = &sessions.borrow()[idx];
            (s.service_name.clone(), s.contact_name.clone())
        };

        let btn = Button::with_label(&format!("📩 {}", srv_name));
        btn.add_css_class("header-btn");
        btn.set_tooltip_text(Some(&format!(
            "Simular mensaje nuevo de {} (reactiva su burbuja si fue cerrada)",
            contact_name
        )));

        let sessions = Rc::clone(&sessions);
        let bubble_widgets = Rc::clone(&bubble_widgets);
        let active_chat_idx = Rc::clone(&active_chat_idx);
        let panel_box = panel_box.clone();
        let messages_box = messages_box.clone();
        let scroll = scroll.clone();
        let cur_panel_w = Rc::clone(&cur_panel_w);
        let update_master_badge = update_master_badge.clone();
        let sync_layout = sync_layout.clone();

        btn.connect_clicked(move |_| {
            let incoming = MockMessage {
                sender: contact_name.clone(),
                text: "¡Mensaje nuevo recibido!".to_string(),
                time: "Ahora".to_string(),
                outgoing: false,
            };

            let is_currently_open =
                *active_chat_idx.borrow() == Some(idx) && panel_box.is_visible();
            {
                let mut sess_list = sessions.borrow_mut();
                let sess = &mut sess_list[idx];
                sess.dismissed = false;
                sess.messages.push(incoming.clone());
                if !is_currently_open {
                    sess.unread_count += 1;
                }
            }

            let unread = sessions.borrow()[idx].unread_count;
            let bw = &bubble_widgets.borrow()[idx];
            bw.overlay.set_visible(true);
            if unread > 0 {
                bw.unread_badge.set_label(&unread.to_string());
                bw.unread_badge.set_visible(true);
            }

            if is_currently_open {
                append_message_widget(&messages_box, &incoming, *cur_panel_w.borrow());
                let adj = scroll.vadjustment();
                adj.set_value(adj.upper());
            }

            update_master_badge();
            sync_layout();
        });

        bar_box.append(&btn);
    }

    let orient_btn = Button::with_label("⚙️ Invertir Orientación");
    orient_btn.add_css_class("header-btn");
    orient_btn.set_tooltip_text(Some(
        "Simula el ajuste de orientación que vivirá en Configuración (Modo Ventana)",
    ));
    {
        let toggle_direction = toggle_direction;
        orient_btn.connect_clicked(move |_| {
            toggle_direction();
        });
    }
    bar_box.append(&orient_btn);

    let initial_layer_lbl = if config.borrow().use_overlay_layer {
        "Capa: Overlay"
    } else {
        "Capa: Top (Fullscreen OK)"
    };
    let layer_btn = Button::with_label(initial_layer_lbl);
    layer_btn.add_css_class("header-btn");
    {
        let config = Rc::clone(&config);
        let main_window = main_window;
        layer_btn.connect_clicked(move |btn| {
            let use_overlay = {
                let mut cfg = config.borrow_mut();
                cfg.use_overlay_layer = !cfg.use_overlay_layer;
                cfg.save();
                cfg.use_overlay_layer
            };
            if use_overlay {
                btn.set_label("Capa: Overlay");
                main_window.set_layer(Layer::Overlay);
            } else {
                btn.set_label("Capa: Top (Fullscreen OK)");
                main_window.set_layer(Layer::Top);
            }
        });
    }
    bar_box.append(&layer_btn);

    let quit_btn = Button::with_label("Salir");
    quit_btn.add_css_class("header-btn");
    quit_btn.add_css_class("close-btn");
    {
        let app = app.clone();
        quit_btn.connect_clicked(move |_| {
            app.quit();
        });
    }
    bar_box.append(&quit_btn);

    bar_win.set_child(Some(&bar_box));
    bar_win.present();
}
