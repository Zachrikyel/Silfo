mod accounts;
mod backends;
mod config;
mod error;
mod icons;
mod media_pipeline;
mod model;
mod storage;
mod telegram_auth;
mod ui;
mod util;

use gtk4::Application;
use gtk4::glib;
use gtk4::prelude::*;

const APP_ID: &str = "org.zachrikyel.silfo";

fn main() -> glib::ExitCode {
    // Permite lanzar una instancia de prueba junto a la app en uso sin que
    // GApplication delegue en la instancia ya abierta y cierre la nueva.
    let app_id = std::env::var("SILFO_APP_ID").unwrap_or_else(|_| APP_ID.to_string());
    let app = Application::builder().application_id(app_id).build();

    app.connect_startup(|_| ui::style::load_css());
    app.connect_activate(ui::build_ui);
    app.run()
}
