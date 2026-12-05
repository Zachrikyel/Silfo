//! Utilidades del Modo Burbuja: orientación, colisiones con bordes y arrastre.

use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Box as GtkBox, Orientation, Overlay, Widget, gdk};
use gtk4_layer_shell::{Edge, LayerShell};
use std::cell::RefCell;
use std::rc::Rc;

use crate::config::{MAX_PANEL_H, MAX_PANEL_W, MIN_PANEL_H, MIN_PANEL_W, PersistedConfig};
use crate::model::{ChatId, ExpandDirection};
use crate::ui::style::{EDGE_SAFETY_MARGIN, MASTER_SIZE, ROOT_SPACING};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResizeEdge {
    None,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ResizeEdge {
    pub(crate) fn cursor_name(self) -> Option<&'static str> {
        match self {
            ResizeEdge::None => None,
            ResizeEdge::Top => Some("n-resize"),
            ResizeEdge::Bottom => Some("s-resize"),
            ResizeEdge::Left => Some("w-resize"),
            ResizeEdge::Right => Some("e-resize"),
            ResizeEdge::TopLeft => Some("nw-resize"),
            ResizeEdge::TopRight => Some("ne-resize"),
            ResizeEdge::BottomLeft => Some("sw-resize"),
            ResizeEdge::BottomRight => Some("se-resize"),
        }
    }
}

/// Calcula posición, orientación y tamaño del panel flotante, y guarda los ajustes
/// cuando el panel queda fuera del monitor. Devuelve la función que reconstruye el
/// layout; se invoca al mover/redimensionar burbujas y al repintar la UI.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_recalculate_layout(
    bubble_window: &ApplicationWindow,
    config: &Rc<RefCell<PersistedConfig>>,
    expanded: &Rc<RefCell<bool>>,
    active_bubble_chat_id: &Rc<RefCell<Option<ChatId>>>,
    is_resizing_panel: &Rc<RefCell<bool>>,
    root_box: &GtkBox,
    dock_box: &GtkBox,
    strip_box: &GtkBox,
    master_overlay: &Overlay,
    chat_panel: &GtkBox,
) -> Rc<dyn Fn()> {
    let bubble_window = bubble_window.clone();
    let config = Rc::clone(config);
    let expanded = Rc::clone(expanded);
    let active_bubble_chat_id = Rc::clone(active_bubble_chat_id);
    let is_resizing_panel = Rc::clone(is_resizing_panel);
    let root_box = root_box.clone();
    let dock_box = dock_box.clone();
    let strip_box = strip_box.clone();
    let master_overlay = master_overlay.clone();
    let chat_panel = chat_panel.clone();

    Rc::new(move || {
        let mut cfg = config.borrow_mut();
        let dir = cfg.direction;
        let is_expanded = *expanded.borrow();
        let panel_open = is_expanded && active_bubble_chat_id.borrow().is_some();

        dock_box.set_orientation(dir.strip_orientation());
        strip_box.set_orientation(dir.strip_orientation());
        root_box.set_orientation(dir.panel_container_orientation());

        let (_, dock_nat, _, _) = dock_box.measure(Orientation::Horizontal, -1);
        let (_, dock_nat_h, _, _) = dock_box.measure(Orientation::Vertical, -1);
        let dock_w = dock_nat.max(MASTER_SIZE);
        let dock_h = dock_nat_h.max(MASTER_SIZE);

        let panel_w = if panel_open { cfg.panel_w } else { 0 };
        let panel_h = if panel_open { cfg.panel_h } else { 0 };

        let total_w = match dir {
            ExpandDirection::Vertical => {
                if panel_open {
                    dock_w + ROOT_SPACING + panel_w
                } else {
                    dock_w
                }
            }
            ExpandDirection::Horizontal => dock_w.max(panel_w),
        };

        let total_h = match dir {
            ExpandDirection::Vertical => dock_h.max(panel_h),
            ExpandDirection::Horizontal => {
                if panel_open {
                    dock_h + ROOT_SPACING + panel_h
                } else {
                    dock_h
                }
            }
        };

        let mut mon_w = 1920;
        let mut mon_h = 1080;
        if let Some(display) = gdk::Display::default()
            && let Some(surface) = bubble_window.surface()
            && let Some(monitor) = display.monitor_at_surface(&surface)
        {
            let geom = monitor.geometry();
            mon_w = geom.width();
            mon_h = geom.height();
        }

        if !*is_resizing_panel.borrow() {
            let open_left = (cfg.x + total_w + EDGE_SAFETY_MARGIN) > mon_w;
            let open_up = (cfg.y + total_h + EDGE_SAFETY_MARGIN) > mon_h;

            let invert_strip = match dir {
                ExpandDirection::Vertical => open_up,
                ExpandDirection::Horizontal => open_left,
            };
            let desired_dock_first: Widget = if invert_strip {
                strip_box.clone().upcast()
            } else {
                master_overlay.clone().upcast()
            };
            if dock_box.first_child().as_ref() != Some(&desired_dock_first) {
                while let Some(child) = dock_box.first_child() {
                    dock_box.remove(&child);
                }
                if invert_strip {
                    dock_box.append(&strip_box);
                    dock_box.append(&master_overlay);
                } else {
                    dock_box.append(&master_overlay);
                    dock_box.append(&strip_box);
                }
            }

            let invert_panel = match dir {
                ExpandDirection::Vertical => open_left,
                ExpandDirection::Horizontal => open_up,
            };
            let desired_root_first: Widget = if invert_panel {
                chat_panel.clone().upcast()
            } else {
                dock_box.clone().upcast()
            };
            if root_box.first_child().as_ref() != Some(&desired_root_first) {
                while let Some(child) = root_box.first_child() {
                    root_box.remove(&child);
                }
                if invert_panel {
                    root_box.append(&chat_panel);
                    root_box.append(&dock_box);
                } else {
                    root_box.append(&dock_box);
                    root_box.append(&chat_panel);
                }
            }
        }

        let max_x = (mon_w - total_w - EDGE_SAFETY_MARGIN).max(8);
        let max_y = (mon_h - total_h - EDGE_SAFETY_MARGIN).max(8);
        let clamped_x = cfg.x.clamp(8, max_x);
        let clamped_y = cfg.y.clamp(8, max_y);

        // El panel también debe caber en el monitor. Guardamos el resultado para que
        // la próxima sesión no vuelva a abrir con un tamaño fuera de pantalla.
        let side_space = 16 + EDGE_SAFETY_MARGIN;
        let max_panel_w = match dir {
            ExpandDirection::Vertical => mon_w - dock_w - ROOT_SPACING - side_space,
            ExpandDirection::Horizontal => mon_w - side_space,
        }
        .clamp(MIN_PANEL_W, MAX_PANEL_W);
        let max_panel_h = match dir {
            ExpandDirection::Vertical => mon_h - side_space,
            ExpandDirection::Horizontal => mon_h - dock_h - ROOT_SPACING - side_space,
        }
        .clamp(MIN_PANEL_H, MAX_PANEL_H);
        let clamped_panel_w = cfg.panel_w.clamp(MIN_PANEL_W, max_panel_w);
        let clamped_panel_h = cfg.panel_h.clamp(MIN_PANEL_H, max_panel_h);

        if clamped_x != cfg.x
            || clamped_y != cfg.y
            || clamped_panel_w != cfg.panel_w
            || clamped_panel_h != cfg.panel_h
        {
            cfg.x = clamped_x;
            cfg.y = clamped_y;
            cfg.panel_w = clamped_panel_w;
            cfg.panel_h = clamped_panel_h;
            cfg.save();
        }

        bubble_window.set_margin(Edge::Left, clamped_x);
        bubble_window.set_margin(Edge::Top, clamped_y);
        bubble_window.set_default_size(1, 1);
    })
}
