//! Registro de motores (backends) de Silfo.
//!
//! La lista de servicios y su fase de llegada se mantiene en `Silfo.md`. Este módulo es la
//! contrapartida en código: declara un único descriptor por motor y el `trait` que cada
//! implementación debe cumplir. Así, al abrir un servicio nuevo solo hay que añadir su
//! descriptor aquí y su módulo hermano.

#![allow(dead_code)] // El registro se usa como documentación viva hasta que lleguen más motores.

#[cfg(test)]
pub mod mock;
pub mod sidecar;
pub mod signal;
pub mod signal_import;
pub mod telegram;

use std::sync::mpsc as std_mpsc;
use tokio::sync::mpsc as tokio_mpsc;

/// Identificador estable de un servicio. No depende del nombre mostrado al usuario.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Telegram,
    Signal,
    WhatsApp,
    WhatsAppBusiness,
    Messenger,
    /// Diferido: el cliente oficial de Discord está migrando a Rust.
    Discord,
    /// Solo en tests: motor determinista sin red.
    #[cfg(test)]
    Mock,
}

impl BackendKind {
    /// Clave usada como prefijo de los IDs de chat (`tg_`, `sg_`, …).
    pub fn chat_prefix(self) -> &'static str {
        match self {
            BackendKind::Telegram => "tg",
            BackendKind::Signal => "sg",
            BackendKind::WhatsApp => "wa",
            BackendKind::WhatsAppBusiness => "wb",
            BackendKind::Messenger => "ms",
            BackendKind::Discord => "dc",
            #[cfg(test)]
            BackendKind::Mock => "mock",
        }
    }
}

/// Estado de implementación de un motor respecto a la hoja de ruta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendStatus {
    Implemented,
    Planned,
}

/// Funciones que un motor puede realizar de verdad.
///
/// La interfaz consulta esta tabla antes de mostrar una acción: un botón que no puede
/// funcionar no debe parecer que sí. Es la frontera entre «motor previsto» y «motor listo».
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub reactions: bool,
    pub edits: bool,
    /// Borrado de mensajes concretos o de todo el historial.
    pub delete_messages: bool,
    /// Borrado del chat completo en el servicio.
    pub delete_chats: bool,
    /// Vaciado del historial completo conservando el chat.
    pub clear_history: bool,
    /// Carpetas del servicio (archivar no cuenta como carpeta personalizada).
    pub folders: bool,
    pub voice_notes: bool,
    pub stickers: bool,
    pub gifs: bool,
    pub location: bool,
    pub media: bool,
    pub threads: bool,
    pub calls: bool,
    pub video_calls: bool,
    pub max_attachment_bytes: u64,
    pub requires_linked_device: bool,
}

impl BackendCapabilities {
    const NONE: Self = Self {
        reactions: false,
        edits: false,
        delete_messages: false,
        delete_chats: false,
        clear_history: false,
        folders: false,
        voice_notes: false,
        stickers: false,
        gifs: false,
        location: false,
        media: false,
        threads: false,
        calls: false,
        video_calls: false,
        max_attachment_bytes: 0,
        requires_linked_device: false,
    };
    const TELEGRAM: Self = Self {
        reactions: true,
        edits: true,
        delete_messages: true,
        delete_chats: true,
        clear_history: true,
        // Archivar y silenciar sí están implementados; crear carpetas no.
        folders: false,
        // Aún no hay envío real de voz/stickers/GIF/ubicación desde el composer.
        voice_notes: false,
        stickers: false,
        gifs: false,
        location: false,
        media: true,
        threads: true,
        calls: false,
        video_calls: false,
        max_attachment_bytes: 2_000_000_000,
        requires_linked_device: false,
    };
    const LINKED_DEVICE: Self = Self {
        reactions: true,
        edits: true,
        delete_messages: true,
        delete_chats: true,
        clear_history: false,
        folders: false,
        voice_notes: false,
        stickers: false,
        gifs: false,
        location: false,
        media: true,
        threads: false,
        calls: false,
        video_calls: false,
        max_attachment_bytes: 100_000_000,
        requires_linked_device: true,
    };
    /// Signal por `signal-cli`: envío, recepción, medios, reacciones y borrado remoto.
    /// La edición queda fuera hasta que signal-cli exponga un flujo estable.
    const SIGNAL: Self = Self {
        reactions: true,
        edits: false,
        delete_messages: true,
        delete_chats: true,
        clear_history: false,
        folders: false,
        voice_notes: false,
        stickers: false,
        gifs: false,
        location: false,
        media: true,
        threads: false,
        calls: false,
        video_calls: false,
        max_attachment_bytes: 100_000_000,
        requires_linked_device: true,
    };
}

/// Descripción de un motor, en paralelo con la tabla de servicios de `Silfo.md`.
#[derive(Clone, Copy, Debug)]
pub struct BackendDescriptor {
    pub kind: BackendKind,
    pub name: &'static str,
    pub phase: u8,
    pub transport: &'static str,
    pub risk: &'static str,
    pub status: BackendStatus,
    pub capabilities: BackendCapabilities,
}

/// Todos los motores previstos por el proyecto, en orden de la hoja de ruta.
///
/// Fuente: tabla «Servicio / Vía prevista / Riesgo / Fase» de `Silfo.md`.
pub static BACKENDS: &[BackendDescriptor] = &[
    BackendDescriptor {
        kind: BackendKind::Telegram,
        name: "Telegram",
        phase: 3,
        transport: "API oficial (grammers / MTProto)",
        risk: "Bajo",
        status: BackendStatus::Implemented,
        capabilities: BackendCapabilities::TELEGRAM,
    },
    BackendDescriptor {
        kind: BackendKind::Signal,
        name: "Signal",
        phase: 4,
        transport: "signal-cli (JSON-RPC, dispositivo vinculado)",
        risk: "Medio: no es oficial",
        status: BackendStatus::Implemented,
        capabilities: BackendCapabilities::SIGNAL,
    },
    BackendDescriptor {
        kind: BackendKind::WhatsApp,
        name: "WhatsApp",
        phase: 5,
        transport: "WhatsApp Web oficial en webview oculta",
        risk: "Medio: consume mucha memoria",
        status: BackendStatus::Planned,
        capabilities: BackendCapabilities::LINKED_DEVICE,
    },
    BackendDescriptor {
        kind: BackendKind::WhatsAppBusiness,
        name: "WhatsApp Business",
        phase: 5,
        transport: "WhatsApp Web oficial en webview oculta",
        risk: "Medio: consume mucha memoria",
        status: BackendStatus::Planned,
        capabilities: BackendCapabilities::LINKED_DEVICE,
    },
    BackendDescriptor {
        kind: BackendKind::Messenger,
        name: "Messenger",
        phase: 6,
        transport: "Sin vía estable definida",
        risk: "Alto: frágil",
        status: BackendStatus::Planned,
        capabilities: BackendCapabilities::NONE,
    },
    BackendDescriptor {
        kind: BackendKind::Discord,
        name: "Discord",
        phase: 7,
        transport: "Diferido: cliente oficial en migración a Rust",
        risk: "Alto: cambiará",
        status: BackendStatus::Planned,
        capabilities: BackendCapabilities::NONE,
    },
];

/// Infiere el motor a partir del prefijo de un ID de chat (`tg_`, `sg_`, …).
pub fn kind_from_chat_id(id: &str) -> Option<BackendKind> {
    let (prefix, _) = id.split_once('_')?;
    BACKENDS
        .iter()
        .find(|b| b.kind.chat_prefix() == prefix)
        .map(|b| b.kind)
}

/// Devuelve las capacidades reales de un motor. La UI debe usarlas para ocultar o
/// deshabilitar acciones antes de que el usuario intente ejecutarlas.
pub fn capabilities(kind: BackendKind) -> BackendCapabilities {
    descriptor(kind).capabilities
}

/// Devuelve el descriptor de un motor por su identificador.
pub fn descriptor(kind: BackendKind) -> &'static BackendDescriptor {
    BACKENDS
        .iter()
        .find(|b| b.kind == kind)
        .expect("todo BackendKind debe tener descriptor en BACKENDS")
}

/// Motores ya implementados, útiles para construir la barra lateral sin duplicar nombres.
pub fn implemented() -> impl Iterator<Item = &'static BackendDescriptor> {
    BACKENDS
        .iter()
        .filter(|b| b.status == BackendStatus::Implemented)
}

/// Contrato común de todo motor. Cada backend define sus propios comandos (entrada) y
/// eventos (salida) y se encarga de funcionar en su propio hilo/runtime.
pub trait Backend {
    type Command: Send + 'static;
    type Event: Send + 'static;

    fn descriptor(&self) -> &'static BackendDescriptor;

    /// Arranca el motor y devuelve el canal por el que se le envían comandos.
    /// Los eventos se publican en `event_tx`, que suele ser leído por el bucle de la UI.
    fn spawn(
        &self,
        event_tx: std_mpsc::Sender<Self::Event>,
    ) -> tokio_mpsc::UnboundedSender<Self::Command>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_registro_cubre_las_fases_de_la_hoja_de_ruta() {
        assert_eq!(BACKENDS.len(), 6);
        assert_eq!(descriptor(BackendKind::Telegram).phase, 3);
        assert_eq!(descriptor(BackendKind::Signal).phase, 4);
        assert_eq!(descriptor(BackendKind::Messenger).phase, 6);
        assert_eq!(descriptor(BackendKind::Discord).phase, 7);
        assert_eq!(implemented().count(), 2);
        assert_eq!(BackendKind::Telegram.chat_prefix(), "tg");

        let tg = capabilities(BackendKind::Telegram);
        assert!(tg.reactions && tg.edits && tg.delete_messages && tg.media);
        assert!(!capabilities(BackendKind::Discord).media);
        assert!(capabilities(BackendKind::WhatsApp).requires_linked_device);
        assert!(capabilities(BackendKind::Signal).media);
        assert!(capabilities(BackendKind::Signal).reactions);
        assert!(capabilities(BackendKind::Signal).delete_messages);
        assert_eq!(kind_from_chat_id("tg_123"), Some(BackendKind::Telegram));
        assert_eq!(kind_from_chat_id("sg_123"), Some(BackendKind::Signal));
        assert_eq!(kind_from_chat_id("local"), None);
    }
}
