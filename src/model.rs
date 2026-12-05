//! Tipos de datos compartidos entre la UI y los motores.

use gtk4::Orientation;
use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;

/// Identificador opaco de una conversación.
///
/// Nunca se interpreta como un entero del protocolo: cada motor decide su formato
/// (`tg_<id>`, `sg_<ACI>`, `sg_group:<base64>`, …) y la UI solo lo transporta.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ChatId(String);

impl ChatId {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for ChatId {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ChatId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl From<String> for ChatId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ChatId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Display for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for ChatId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ChatId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for ChatId {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<ChatId> for String {
    fn eq(&self, other: &ChatId) -> bool {
        *self == other.0
    }
}

impl PartialEq<ChatId> for &str {
    fn eq(&self, other: &ChatId) -> bool {
        *self == other.0
    }
}

/// Identificador opaco de un mensaje dentro de su conversación.
///
/// Telegram usa enteros secuenciales y Signal usa marcas de tiempo en milisegundos.
/// Ambos caben en `i64`, pero el tipo no promete que el valor sea numérico: el orden
/// y las comparaciones se resuelven con [`MessageId::as_i64`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct MessageId(String);

impl MessageId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Valor numérico para comparar con los marcadores de lectura. Los IDs no
    /// numéricos se tratan como `0` para no romper la UI.
    pub(crate) fn as_i64(&self) -> i64 {
        self.0.parse().unwrap_or(0)
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.as_i64() == 0
    }

    pub(crate) fn from_timestamp(timestamp_ms: i64) -> Self {
        Self(timestamp_ms.to_string())
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<i32> for MessageId {
    fn from(value: i32) -> Self {
        Self(value.to_string())
    }
}

impl From<i64> for MessageId {
    fn from(value: i64) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for MessageId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for MessageId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl PartialEq<str> for MessageId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for MessageId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialOrd for MessageId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MessageId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_i64()
            .cmp(&other.as_i64())
            .then_with(|| self.0.cmp(&other.0))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpandDirection {
    Vertical,
    Horizontal,
}

impl ExpandDirection {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ExpandDirection::Vertical => "vertical",
            ExpandDirection::Horizontal => "horizontal",
        }
    }

    pub(crate) fn from_str(s: &str) -> Self {
        match s.trim() {
            "horizontal" => ExpandDirection::Horizontal,
            _ => ExpandDirection::Vertical,
        }
    }

    pub(crate) fn strip_orientation(self) -> Orientation {
        match self {
            ExpandDirection::Vertical => Orientation::Vertical,
            ExpandDirection::Horizontal => Orientation::Horizontal,
        }
    }

    pub(crate) fn panel_container_orientation(self) -> Orientation {
        match self {
            ExpandDirection::Vertical => Orientation::Horizontal,
            ExpandDirection::Horizontal => Orientation::Vertical,
        }
    }

    pub(crate) fn toggle_label(self) -> &'static str {
        match self {
            ExpandDirection::Vertical => "⇅ Vertical",
            ExpandDirection::Horizontal => "⇄ Horizontal",
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatCategory {
    Direct,
    GroupOrChannel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CenterTab {
    Direct,
    Groups,
    MutedAndArchived,
}

/// Estado activo de la barra de entrada cuando el usuario responde o edita un mensaje
#[derive(Clone)]
pub(crate) enum ComposeAction {
    Reply {
        chat_id: ChatId,
        msg_id: MessageId,
        sender: String,
        author_id: Option<String>,
        preview: String,
    },
    Edit {
        chat_id: ChatId,
        msg_id: MessageId,
        original_text: String,
    },
}

/// Tipo de archivo adjunto ya presente en `image_path` (nombre heredado por compatibilidad).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum MediaKind {
    #[default]
    None,
    Photo,
    Sticker,
    Video,
    Audio,
    Voice,
}

/// Estado explícito de la descarga multimedia de un mensaje.
///
/// La UI nunca debe inferir «descargando» solo porque `image_path` sea `None`:
/// un mensaje sin medio, uno en cola y uno que falló se ven distintos y este
/// estado permite mostrar reintento en lugar de una espera infinita.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum MediaDownloadState {
    /// Sin descarga solicitada (o el mensaje no tiene multimedia descargable).
    #[default]
    NotStarted,
    /// Esperando un turno de la cola acotada del motor.
    Queued,
    /// Descarga en curso.
    Downloading,
    /// Archivo validado y disponible en `image_path`.
    Ready,
    /// La descarga terminó con error; la UI ofrece reintentar.
    Failed,
}

/// Expiración de una multimedia. El protocolo la representa con un `ttl_period`
/// numérico, pero la UI no debe tratar `0x7FFFFFFF` como una cuenta atrás real.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageExpiration {
    /// Sin autodestrucción.
    Normal,
    /// «Ver una sola vez»: se muestra una vez y se destruye al cerrar, sin temporizador.
    ViewOnce,
    /// Temporizado: `ttl` segundos desde que se abre.
    Timed(i32),
}

impl MessageExpiration {
    /// Valor que usa Telegram para «ver una sola vez».
    pub(crate) const VIEW_ONCE_TTL: i32 = i32::MAX;

    pub(crate) fn from_ttl(ttl_seconds: Option<i32>) -> Self {
        match ttl_seconds {
            None | Some(0) => MessageExpiration::Normal,
            Some(Self::VIEW_ONCE_TTL) => MessageExpiration::ViewOnce,
            Some(seconds) if seconds > 0 => MessageExpiration::Timed(seconds),
            Some(_) => MessageExpiration::Normal,
        }
    }

    pub(crate) fn is_ephemeral(self) -> bool {
        !matches!(self, MessageExpiration::Normal)
    }

    /// Etiqueta corta para la burbuja («ver una sola vez» o «30 s»).
    pub(crate) fn badge(self) -> &'static str {
        match self {
            MessageExpiration::Normal => "",
            MessageExpiration::ViewOnce => "ver una sola vez",
            MessageExpiration::Timed(_) => "temporizado",
        }
    }
}

/// Presencia de un contacto privado. Los estados que el protocolo oculta por
/// privacidad se representan como `Unknown`, nunca como «recientemente».
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Presence {
    Online {
        /// Marca temporal (ms) en la que caduca el «en línea».
        expires_at: Option<i64>,
    },
    Offline {
        /// Marca temporal (ms) de la última conexión.
        at: i64,
    },
    Recently,
    LastWeek,
    LastMonth,
    #[default]
    Unknown,
}

#[derive(Clone)]
pub(crate) struct MockMessage {
    pub(crate) id: MessageId,
    /// Identidad del remitente en el protocolo (ACI/número en Signal, user id en Telegram).
    /// La UI sigue mostrando `sender`; este campo solo lo usan reacciones y citas.
    pub(crate) author_id: Option<String>,
    pub(crate) sender: String,
    pub(crate) text: String,
    pub(crate) markup_text: String,
    pub(crate) preview_text: String,
    pub(crate) time: String,
    pub(crate) outgoing: bool,
    pub(crate) edited: bool,
    pub(crate) reply_to_id: Option<MessageId>,
    pub(crate) reply_to_preview: Option<String>,
    pub(crate) image_path: Option<PathBuf>,
    pub(crate) media_kind: MediaKind,
    /// Estado de descarga del adjunto. No se persiste: al recargar se deduce de
    /// `image_path` y `media_kind`.
    pub(crate) media_state: MediaDownloadState,
    pub(crate) is_sticker: bool,
    pub(crate) grouped_id: Option<i64>,
    pub(crate) views: Option<i32>,
    pub(crate) reactions: Vec<(String, i32)>,
    /// Reacción elegida por el usuario en este mensaje, si la hay. El recuento
    /// global de `reactions` no permite saber si el usuario ya reaccionó.
    pub(crate) my_reaction: Option<String>,
    /// Segundos de autodestrucción de la multimedia (fotos/documentos de «ver una sola vez»).
    pub(crate) ttl_seconds: Option<i32>,
    /// Peso del adjunto en bytes, para la tarjeta multimedia.
    pub(crate) media_size: Option<u64>,
    /// Nombre original del documento, si el protocolo lo expone.
    pub(crate) media_name: Option<String>,
    /// El usuario ya abrió la multimedia efímera; la burbuja se sustituye por «caducado».
    pub(crate) ephemeral_consumed: bool,
}

#[derive(Clone)]
pub(crate) struct ChatSession {
    pub(crate) id: ChatId,
    pub(crate) contact_name: String,
    pub(crate) initials: String,
    pub(crate) service_name: String,
    pub(crate) service_badge: String,
    pub(crate) service_css_class: String,
    pub(crate) avatar_color_class: String,
    pub(crate) avatar_path: Option<PathBuf>,
    pub(crate) unread_count: u32,
    /// Fijado localmente por el usuario; se ordena antes que el resto.
    pub(crate) pinned: bool,
    /// Mensaje fijado del diálogo. `None` si no hay ninguno.
    pub(crate) pinned_msg_id: Option<MessageId>,
    /// Previsualización del fijado, aunque no esté en el historial cargado.
    pub(crate) pinned_preview: Option<String>,
    /// Colección completa de fijados con su previsualización. Telegram admite
    /// varios; la barra recorre esta lista en orden.
    pub(crate) pinned_messages: Vec<(MessageId, String)>,
    pub(crate) read_inbox_max_id: i64,
    pub(crate) read_outbox_max_id: i64,
    pub(crate) unread_divider_max_id: Option<i64>,
    /// El usuario marcó este chat como no leído; los syncs remotos no deben limpiarlo.
    pub(crate) forced_unread: bool,
    pub(crate) dismissed: bool,
    pub(crate) history_loaded: bool,
    pub(crate) category: ChatCategory,
    /// Archivado en una carpeta del servicio. Independiente del silencio.
    pub(crate) archived: bool,
    /// Silenciado (notificaciones). Independiente del archivo.
    pub(crate) muted: bool,
    /// Marca temporal (ms) hasta la que dura el silencio; `None` si no aplica.
    pub(crate) mute_until: Option<i64>,
    /// Carpeta del servicio a la que pertenece el chat, si la conoce.
    pub(crate) folder_id: Option<i32>,
    /// Presencia del contacto en chats privados. `None` en grupos/canales.
    pub(crate) presence: Option<Presence>,
    pub(crate) messages: Vec<MockMessage>,
}

impl ChatSession {
    pub(crate) fn matches_tab(&self, tab: CenterTab) -> bool {
        match tab {
            CenterTab::Direct => {
                !self.is_muted_or_archived() && self.category == ChatCategory::Direct
            }
            CenterTab::Groups => {
                !self.is_muted_or_archived() && self.category == ChatCategory::GroupOrChannel
            }
            CenterTab::MutedAndArchived => self.is_muted_or_archived(),
        }
    }

    pub(crate) fn is_muted_or_archived(&self) -> bool {
        self.archived || self.muted
    }

    pub(crate) fn show_in_floating_bubbles(&self) -> bool {
        !self.dismissed && !self.is_muted_or_archived() && self.category == ChatCategory::Direct
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_id_compara_con_texto_y_expone_su_prefijo() {
        let id = ChatId::new("tg_42");
        assert_eq!(id, "tg_42");
        assert!(id.starts_with("tg_"));
        assert_eq!(id.to_string(), "tg_42");
    }

    #[test]
    fn message_id_ordena_por_valor_numerico_no_lexicografico() {
        assert!(MessageId::from("9").as_i64() < MessageId::from("10").as_i64());
        assert_eq!(
            MessageId::from_timestamp(1_700_000_000_000).as_i64(),
            1_700_000_000_000
        );
        assert!(MessageId::default().is_zero());
        assert_eq!(MessageId::from("no-numerico").as_i64(), 0);
    }

    #[test]
    fn el_estado_multimedia_empieza_sin_iniciar_y_distingue_fallo() {
        assert_eq!(
            MediaDownloadState::default(),
            MediaDownloadState::NotStarted
        );
        assert_ne!(MediaDownloadState::Failed, MediaDownloadState::Downloading);
        assert_ne!(MediaDownloadState::Ready, MediaDownloadState::Queued);
    }

    #[test]
    fn la_expiracion_distingue_ver_una_vez_de_temporizado() {
        assert_eq!(
            MessageExpiration::from_ttl(Some(MessageExpiration::VIEW_ONCE_TTL)),
            MessageExpiration::ViewOnce
        );
        assert_eq!(
            MessageExpiration::from_ttl(Some(30)),
            MessageExpiration::Timed(30)
        );
        assert_eq!(MessageExpiration::from_ttl(None), MessageExpiration::Normal);
        assert_eq!(
            MessageExpiration::from_ttl(Some(0)),
            MessageExpiration::Normal
        );
        assert!(!MessageExpiration::ViewOnce.badge().is_empty());
        assert_eq!(MessageExpiration::Normal.badge(), "");
    }
}
