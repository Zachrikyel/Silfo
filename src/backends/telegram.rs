//! Motor de Telegram (MTProto) sobre `grammers`.
//!
//! Implementa el `trait Backend` del registro de motores. Todo el tráfico entra por
//! `TelegramCommand` y sale por `TelegramEvent`, de modo que la UI no conoce MTProto.

use crate::backends::{Backend, BackendDescriptor, BackendKind};
use crate::config::{PersistedConfig, TelegramApiCredentials};
use crate::media_pipeline::{
    DOWNLOAD_CONCURRENCY, cached_media_is_valid, claim_download, download_semaphore,
    finalize_download, finalize_image_download, part_path, prune_media_cache, remove_cached_file,
};
use crate::model::{
    CenterTab, ChatCategory, ChatId, ChatSession, MediaDownloadState, MediaKind, MessageId,
    MockMessage, Presence,
};
use crate::storage::Storage;
use crate::telegram_auth::{qr_payload, refresh_delay};
use crate::util::{
    compute_initials, escape_and_autolink_segment, is_renderable_image_file, media_kind_from_path,
    pick_avatar_color_class, single_line_preview,
};
use grammers_client::client::PasswordToken;
use grammers_client::media::{InputAudio, InputMedia, InputVideo, Media};
use grammers_client::sender::SenderPoolFatHandle;
use grammers_client::sender::UpdatesConfiguration;
use grammers_client::session::storages::MemorySession;
use grammers_client::session::types::PeerRef;
use grammers_client::session::types::{DcOption, PeerId, PeerInfo, UpdatesState};
use grammers_client::session::{Session, SessionData};
use grammers_client::tl;
use grammers_client::update::Update;
use grammers_client::{Client, InvocationError, SenderPool, SignInError};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as TokioMutex, mpsc as tokio_mpsc};

#[derive(Clone)]
pub(crate) enum TelegramCommand {
    /// Comprueba la sesión guardada. Si no hay autorización, solo informa: el QR se pide
    /// explícitamente desde el Inicio.
    ConnectAndCheck,
    /// Uso interno: el canal de actualizaciones se cayó. Reinicia el cliente y
    /// programa un reintento con backoff.
    Reconnect,
    /// Uso interno: reintento programado. La generación evita que un temporizador
    /// viejo reconecte después de un logout o de otro reintento.
    RetryConnect {
        generation: u64,
    },
    /// Pide un token nuevo (botón «Generar nuevo código» o renovación por vencimiento).
    StartQrLogin,
    CancelQrLogin,
    /// Uso interno: expiración programada del token actual.
    QrExpired {
        generation: u64,
    },
    /// Reserva: si la cuenta pide 2FA después de escanear, se muestra solo este campo.
    SubmitPassword {
        password: String,
    },
    LoadHistory {
        chat_id: ChatId,
        read_inbox_max_id: i64,
    },
    MarkAsRead {
        chat_id: ChatId,
    },
    /// Fuerza el estado «no leído» en la UI. grammers no expone markAsUnread en su esquema TL,
    /// así que el motor confirma el cambio por evento para que los syncs no lo pisen.
    MarkAsUnread {
        chat_id: ChatId,
    },
    SendMessage {
        chat_id: ChatId,
        text: String,
        reply_to_msg_id: Option<MessageId>,
    },
    SendAttachment {
        chat_id: ChatId,
        path: PathBuf,
        caption: String,
        reply_to_msg_id: Option<MessageId>,
        as_file: bool,
    },
    EditMessage {
        chat_id: ChatId,
        msg_id: MessageId,
        new_text: String,
    },
    DeleteMessage {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    SendReaction {
        chat_id: ChatId,
        msg_id: MessageId,
        emoji: Option<String>,
    },
    /// Descarga bajo demanda de un vídeo/documento que no se cacheó automáticamente.
    DownloadMessageMedia {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    /// Carga una ventana de contexto alrededor de un mensaje que no está en el
    /// historial reciente (navegación a fijados o a resultados de búsqueda).
    LoadMessageContext {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    /// Búsqueda remota en el historial completo del chat.
    SearchMessages {
        chat_id: ChatId,
        query: String,
        generation: u64,
    },
    ForwardMessage {
        from_chat_id: ChatId,
        msg_id: MessageId,
        to_chat_id: ChatId,
    },
    /// Marca una multimedia efímera como vista y borra su archivo del disco.
    ConsumeEphemeral {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    /// Garantiza el avatar de un chat abierto o recién aparecido.
    EnsureAvatar {
        chat_id: ChatId,
    },
    /// Registra un peer descubierto por un mensaje entrante. Sin esto, los chats
    /// que no venían en la primera página de diálogos no podían pedir avatar.
    RegisterPeer {
        chat_id: ChatId,
        peer_ref: PeerRef,
    },
    SetPinnedMessage {
        chat_id: ChatId,
        msg_id: Option<MessageId>,
    },
    SetMuted {
        chat_id: ChatId,
        muted: bool,
    },
    ArchiveChat {
        chat_id: ChatId,
        archived: bool,
    },
    PinChat {
        chat_id: ChatId,
        pinned: bool,
    },
    ClearOrDeleteChat {
        chat_id: ChatId,
        just_clear: bool,
    },
    Logout {
        // true conserva el QR automatico de la tarjeta; false vuelve al Home.
        restart_qr: bool,
    },
}

#[allow(clippy::large_enum_variant)] // Los eventos llevan Vec de chats/mensajes.
#[derive(Clone)]
pub(crate) enum TelegramEvent {
    /// Sesión autorizada: la UI puede marcar la cuenta como conectada.
    Connected {
        status_text: String,
    },
    /// Progreso de conexión, QR o 2FA. Nunca implica perder la sesión guardada.
    Connecting {
        status_text: String,
    },
    /// La sesión guardada ya no es válida. Es el único caso, junto con `LoggedOut`,
    /// en el que la UI debe olvidar la cuenta.
    SessionLost {
        status_text: String,
    },
    /// El usuario cerró la sesión explícitamente.
    LoggedOut {
        status_text: String,
    },
    /// El usuario canceló el acceso por QR.
    LoginCancelled {
        status_text: String,
    },
    /// Fallo no fatal (envío, historial, red, QR). No borra la sesión ni cambia
    /// el estado de una cuenta que sigue conectada.
    OperationError(String),
    /// Token listo para dibujar en la tarjeta de acceso.
    QrReady {
        url: String,
        svg: String,
        valid_for: u64,
    },
    /// Telegram confirmó la lectura; se está confirmando la autorización.
    QrScanned,
    QrCancelled,
    PasswordRequired,
    DialogsLoaded(Vec<ChatSession>),
    ReadStatesSynced(Vec<(ChatId, u32, i64, i64)>),
    UnreadMarked {
        chat_id: ChatId,
    },
    AvatarDownloaded {
        chat_id: ChatId,
        avatar_path: PathBuf,
    },
    HistoryLoaded {
        chat_id: ChatId,
        messages: Vec<MockMessage>,
    },
    MessageMediaDownloaded {
        chat_id: ChatId,
        msg_id: MessageId,
        image_path: PathBuf,
        media_kind: MediaKind,
    },
    /// Terminal de error: la UI debe mostrar un motivo y ofrecer reintento.
    MessageMediaDownloadFailed {
        chat_id: ChatId,
        msg_id: MessageId,
        reason: String,
    },
    /// Ventana de contexto alrededor de un mensaje antiguo. Sustituye al
    /// historial reciente mientras se está en modo contexto.
    MessageContextLoaded {
        chat_id: ChatId,
        messages: Vec<MockMessage>,
        target_id: MessageId,
    },
    /// No se pudo recuperar el mensaje fijado; no se debe avanzar al siguiente.
    MessageNavigationFailed {
        chat_id: ChatId,
        msg_id: MessageId,
        reason: String,
    },
    MessageSearchResults {
        chat_id: ChatId,
        query: String,
        generation: u64,
        messages: Vec<MockMessage>,
    },
    MessageSearchFailed {
        chat_id: ChatId,
        query: String,
        generation: u64,
        reason: String,
    },
    IncomingMessage {
        chat_id: ChatId,
        contact_name: String,
        message: MockMessage,
    },
    /// Borrado remoto (para todos o desde otro dispositivo) en tiempo real.
    MessagesDeleted {
        chat_id: ChatId,
        msg_ids: Vec<MessageId>,
    },
    /// El historial remoto se truncó; la UI descarta lo anterior al corte.
    HistoryTruncated {
        chat_id: ChatId,
        before_id: i64,
    },
    /// La diferencia de `pts` es demasiado grande: hay que recargar el historial del canal.
    HistoryReloadRequested {
        chat_id: ChatId,
    },
    /// El servidor cambió el pin del chat (fijado o quitado desde otro dispositivo).
    ChatPinned {
        chat_id: ChatId,
        pinned: bool,
    },
    /// Lista completa de chats fijados de la carpeta principal.
    PinnedDialogsSynced(Vec<ChatId>),
    /// El destinatario leyó hasta `max_id`; actualiza el doble chulo sin esperar al polling.
    OutboxRead {
        chat_id: ChatId,
        max_id: i64,
    },
    /// El historial del chat se vació en el servicio.
    HistoryCleared {
        chat_id: ChatId,
    },
    /// Cambió el mensaje fijado del diálogo.
    PinnedMessageSynced {
        chat_id: ChatId,
        msg_id: Option<MessageId>,
        preview: Option<String>,
    },
    /// El chat se archivó o desarchivó (también desde otro dispositivo).
    ChatArchived {
        chat_id: ChatId,
        archived: bool,
    },
    /// Cambió el silenciado del chat.
    ChatMuted {
        chat_id: ChatId,
        muted: bool,
    },
    /// Chats fijados guardados en el almacén; la UI los aplica tras cargar diálogos.
    PinnedChats(Vec<ChatId>),
    /// Colección completa de mensajes fijados de un chat, con previsualización.
    PinnedMessagesSynced {
        chat_id: ChatId,
        pins: Vec<(MessageId, String)>,
    },
    /// La presencia de un contacto cambió en el servidor.
    PresenceUpdated {
        chat_id: ChatId,
        presence: Presence,
    },
    /// Llegó una actualización de reacciones (propia o de otro dispositivo).
    MessageReactionsUpdated {
        chat_id: ChatId,
        msg_id: MessageId,
        reactions: Vec<(String, i32)>,
        my_reaction: Option<String>,
    },
    /// El chat se eliminó en el servicio; ahora la UI puede retirarlo.
    ChatDeleted {
        chat_id: ChatId,
    },
    /// Telegram confirmó el consumo de una multimedia efímera.
    EphemeralConsumed {
        chat_id: ChatId,
        msg_id: MessageId,
    },
}

pub(crate) fn spawn_telegram_runtime(
    event_tx: std_mpsc::Sender<TelegramEvent>,
) -> tokio_mpsc::UnboundedSender<TelegramCommand> {
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<TelegramCommand>();
    let worker_cmd_tx = cmd_tx.clone();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("No se pudo iniciar el runtime tokio para Telegram");

        rt.block_on(run_telegram_worker(cmd_rx, worker_cmd_tx, event_tx));
    });

    cmd_tx
}

fn media_extension(kind: DownloadableKind) -> &'static str {
    match kind {
        DownloadableKind::Sticker => "webp",
        DownloadableKind::Photo => "jpg",
        DownloadableKind::Video => "mp4",
        DownloadableKind::Audio => "m4a",
        DownloadableKind::Voice => "ogg",
        DownloadableKind::None => "bin",
    }
}

/// MIME mínimo para que Telegram muestre vídeo/audio como tales al enviarlos.
fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

/// Los vídeos grandes se descargan solo bajo demanda; los pequeños se cachean como
/// una foto. El resto de multimedia siempre se precarga.
fn should_auto_download(kind: DownloadableKind, size: Option<usize>) -> bool {
    match kind {
        DownloadableKind::Photo
        | DownloadableKind::Sticker
        | DownloadableKind::Audio
        | DownloadableKind::Voice => true,
        DownloadableKind::Video => size.is_some_and(|bytes| bytes <= 15 * 1024 * 1024),
        DownloadableKind::None => false,
    }
}

/// Metadatos de multimedia que la UI necesita para la tarjeta (peso, nombre y TTL).
#[derive(Default, Clone)]
pub(crate) struct MediaMetadata {
    pub(crate) ttl_seconds: Option<i32>,
    pub(crate) size: Option<u64>,
    pub(crate) name: Option<String>,
}

/// Traduce el estado nativo de Telegram al dominio. Los estados que el
/// protocolo oculta por privacidad se representan como `Unknown`, nunca como
/// «recientemente».
fn presence_from_peer(peer: &grammers_client::peer::Peer) -> Option<Presence> {
    let grammers_client::peer::Peer::User(user) = peer else {
        return None;
    };
    match user.status() {
        tl::enums::UserStatus::Online(status) => Some(Presence::Online {
            expires_at: Some(i64::from(status.expires) * 1000),
        }),
        tl::enums::UserStatus::Offline(status) => Some(Presence::Offline {
            at: i64::from(status.was_online) * 1000,
        }),
        tl::enums::UserStatus::Recently(_) => Some(Presence::Recently),
        tl::enums::UserStatus::LastWeek(_) => Some(Presence::LastWeek),
        tl::enums::UserStatus::LastMonth(_) => Some(Presence::LastMonth),
        tl::enums::UserStatus::Empty => Some(Presence::Unknown),
    }
}

pub(crate) fn media_metadata(msg: &grammers_client::message::Message) -> MediaMetadata {
    let mut meta = MediaMetadata::default();
    #[allow(unreachable_patterns)]
    if let tl::enums::Message::Message(raw_m) = &msg.raw {
        meta.ttl_seconds = raw_m.ttl_period;
    }
    if let Some(media) = msg.media() {
        match &media {
            Media::Photo(photo) => {
                meta.ttl_seconds = meta.ttl_seconds.or(photo.ttl_seconds());
                meta.size = photo.size().map(|size| size as u64);
            }
            Media::Document(doc) => {
                meta.ttl_seconds = meta.ttl_seconds.or(doc.raw.ttl_seconds);
                meta.size = doc.size().map(|size| size as u64);
                meta.name = doc
                    .name()
                    .filter(|name| !name.is_empty())
                    .map(str::to_string);
            }
            _ => {}
        }
    }
    meta
}

/// Tamaño del adjunto para decidir la auto-descarga.
pub(crate) fn downloadable_size(msg: &grammers_client::message::Message) -> Option<usize> {
    msg.media().and_then(|media| match &media {
        Media::Document(doc) => doc.size(),
        Media::Photo(photo) => photo.size(),
        _ => None,
    })
}

fn media_kind_from_downloadable(kind: DownloadableKind) -> MediaKind {
    match kind {
        DownloadableKind::Photo => MediaKind::Photo,
        DownloadableKind::Sticker => MediaKind::Sticker,
        DownloadableKind::Video => MediaKind::Video,
        DownloadableKind::Audio => MediaKind::Audio,
        DownloadableKind::Voice => MediaKind::Voice,
        DownloadableKind::None => MediaKind::None,
    }
}

pub(crate) fn build_mock_message_from_tg(
    msg: &grammers_client::message::Message,
    fallback_sender: &str,
    existing_img: Option<PathBuf>,
) -> (MockMessage, DownloadableKind) {
    let msg_id = msg.id();
    let (text, preview_text, dl_kind) = describe_message_text_and_media(msg);
    let markup_text = if text.is_empty() {
        String::new()
    } else {
        format_telegram_markup(&text, msg.fmt_entities())
    };
    let outgoing = msg.outgoing();
    let sender = if outgoing {
        "Tú".to_string()
    } else {
        msg.sender()
            .and_then(|p| p.name())
            .unwrap_or(fallback_sender)
            .to_string()
    };
    let time = format_tg_timestamp(&msg.date().to_string());
    let (grouped_id, views, reactions, edited, reply_to_id, my_reaction) =
        extract_message_interactions(msg);
    let media_meta = media_metadata(msg);

    (
        MockMessage {
            id: MessageId::from(msg_id),
            author_id: None,
            sender,
            text,
            markup_text,
            preview_text,
            time,
            outgoing,
            edited,
            reply_to_id,
            reply_to_preview: None,
            media_state: if existing_img.is_some() {
                crate::model::MediaDownloadState::Ready
            } else {
                crate::model::MediaDownloadState::NotStarted
            },
            image_path: existing_img,
            media_kind: media_kind_from_downloadable(dl_kind),
            is_sticker: dl_kind == DownloadableKind::Sticker,
            grouped_id,
            views,
            reactions,
            my_reaction,
            ttl_seconds: media_meta.ttl_seconds,
            media_size: media_meta.size,
            media_name: media_meta.name,
            ephemeral_consumed: false,
        },
        dl_kind,
    )
}

/// Tipo de adjunto de Telegram ya presente en disco. Vive aquí (y no en `util`)
/// porque solo lo producen los documentos de MTProto.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadableKind {
    None,
    Photo,
    Sticker,
    Video,
    Audio,
    Voice,
}

/// Clasifica los documentos de Telegram para saber si hay que ofrecer un reproductor.
/// Las notas de voz se reconocen por el atributo `Audio.voice`, no por la extensión.
fn classify_document(
    doc: &grammers_client::media::Document,
    raw: &str,
) -> (String, String, DownloadableKind) {
    let mime = doc.mime_type().unwrap_or_default();
    let is_voice = matches!(
        doc.raw.document,
        Some(tl::enums::Document::Document(ref d))
            if d.attributes.iter().any(|attr| matches!(
                attr,
                tl::enums::DocumentAttribute::Audio(audio) if audio.voice
            ))
    );

    let (label, kind) = if is_voice {
        ("🎙️ Nota de voz", DownloadableKind::Voice)
    } else if mime.starts_with("video/") {
        ("🎞️ Vídeo", DownloadableKind::Video)
    } else if mime.starts_with("audio/") {
        ("🎵 Audio", DownloadableKind::Audio)
    } else {
        ("📎 Archivo adjunto", DownloadableKind::None)
    };

    if raw.is_empty() {
        (label.to_string(), label.to_string(), kind)
    } else {
        let text = format!("{label}: {raw}");
        (text.clone(), text, kind)
    }
}

pub(crate) fn describe_message_text_and_media(
    msg: &grammers_client::message::Message,
) -> (String, String, DownloadableKind) {
    let raw = msg.text().trim();
    if let Some(media) = msg.media() {
        match media {
            Media::Photo(_) => {
                if raw.is_empty() {
                    (
                        String::new(),
                        "📷 Foto".to_string(),
                        DownloadableKind::Photo,
                    )
                } else {
                    (
                        raw.to_string(),
                        format!("📷 {}", raw),
                        DownloadableKind::Photo,
                    )
                }
            }
            Media::Sticker(_) => (
                String::new(),
                "✨ Sticker".to_string(),
                DownloadableKind::Sticker,
            ),
            Media::Document(doc) => classify_document(&doc, raw),
            Media::Poll(_) => (
                "📊 Encuesta".to_string(),
                "📊 Encuesta".to_string(),
                DownloadableKind::None,
            ),
            Media::Contact(_) => (
                "👤 Contacto compartido".to_string(),
                "👤 Contacto compartido".to_string(),
                DownloadableKind::None,
            ),
            Media::Geo(_) | Media::GeoLive(_) | Media::Venue(_) => (
                "📍 Ubicación".to_string(),
                "📍 Ubicación".to_string(),
                DownloadableKind::None,
            ),
            _ => {
                if raw.is_empty() {
                    (
                        "📎 Multimedia".to_string(),
                        "📎 Multimedia".to_string(),
                        DownloadableKind::None,
                    )
                } else {
                    (raw.to_string(), raw.to_string(), DownloadableKind::None)
                }
            }
        }
    } else if raw.is_empty() {
        (
            "Mensaje de servicio".to_string(),
            "Mensaje de servicio".to_string(),
            DownloadableKind::None,
        )
    } else {
        (raw.to_string(), raw.to_string(), DownloadableKind::None)
    }
}

fn utf16_offset_to_byte_idx(s: &str, utf16_target: usize) -> usize {
    let mut cur_utf16 = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if cur_utf16 >= utf16_target {
            return byte_idx;
        }
        cur_utf16 += ch.len_utf16();
    }
    s.len()
}

pub(crate) fn format_telegram_markup(
    raw_text: &str,
    entities_opt: Option<&Vec<tl::enums::MessageEntity>>,
) -> String {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let Some(entities) = entities_opt else {
        return escape_and_autolink_segment(trimmed);
    };
    if entities.is_empty() {
        return escape_and_autolink_segment(trimmed);
    }

    #[derive(Clone)]
    enum SpanStyle {
        TextUrl(String),
        Url,
        Mention,
        Bold,
        Italic,
        Code,
    }

    let mut spans: Vec<(usize, usize, SpanStyle)> = Vec::new();
    for ent in entities {
        #[allow(unreachable_patterns)]
        match ent {
            tl::enums::MessageEntity::TextUrl(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::TextUrl(e.url.clone())));
            }
            tl::enums::MessageEntity::Url(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::Url));
            }
            tl::enums::MessageEntity::Mention(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::Mention));
            }
            tl::enums::MessageEntity::Bold(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::Bold));
            }
            tl::enums::MessageEntity::Italic(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::Italic));
            }
            tl::enums::MessageEntity::Code(e) => {
                let start = e.offset.max(0) as usize;
                let end = start + (e.length.max(0) as usize);
                spans.push((start, end, SpanStyle::Code));
            }
            _ => {}
        }
    }

    if spans.is_empty() {
        return escape_and_autolink_segment(raw_text);
    }

    spans.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            let prio = |s: &SpanStyle| match s {
                SpanStyle::TextUrl(_) | SpanStyle::Url | SpanStyle::Mention => 0,
                SpanStyle::Bold | SpanStyle::Italic | SpanStyle::Code => 1,
            };
            prio(&a.2).cmp(&prio(&b.2))
        })
    });

    let mut out = String::with_capacity(raw_text.len() + 64);
    let mut cursor_byte = 0usize;
    let mut cursor_utf16 = 0usize;

    for (start_u16, end_u16, style) in spans {
        if start_u16 < cursor_utf16 || end_u16 <= start_u16 {
            continue;
        }
        let b_start = utf16_offset_to_byte_idx(raw_text, start_u16);
        let b_end = utf16_offset_to_byte_idx(raw_text, end_u16);
        if b_start < cursor_byte || b_end > raw_text.len() || b_start >= b_end {
            continue;
        }

        if b_start > cursor_byte {
            out.push_str(&escape_and_autolink_segment(
                &raw_text[cursor_byte..b_start],
            ));
        }

        let slice = &raw_text[b_start..b_end];
        let esc_slice = gtk4::glib::markup_escape_text(slice);

        match style {
            SpanStyle::TextUrl(url) => {
                let full_url = if url.starts_with("http://") || url.starts_with("https://") {
                    url
                } else {
                    format!("https://{}", url)
                };
                let esc_url = gtk4::glib::markup_escape_text(&full_url);
                out.push_str(&format!("<a href=\"{}\"><b>{}</b></a>", esc_url, esc_slice));
            }
            SpanStyle::Url => {
                let clean = slice.trim();
                let full_url = if clean.starts_with("http://") || clean.starts_with("https://") {
                    clean.to_string()
                } else {
                    format!("https://{}", clean)
                };
                let esc_url = gtk4::glib::markup_escape_text(&full_url);
                out.push_str(&format!("<a href=\"{}\">{}</a>", esc_url, esc_slice));
            }
            SpanStyle::Mention => {
                let handle = slice.trim().trim_start_matches('@');
                let esc_url = gtk4::glib::markup_escape_text(&format!("https://t.me/{}", handle));
                out.push_str(&format!("<a href=\"{}\">{}</a>", esc_url, esc_slice));
            }
            SpanStyle::Bold => {
                out.push_str(&format!("<b>{}</b>", esc_slice));
            }
            SpanStyle::Italic => {
                out.push_str(&format!("<i>{}</i>", esc_slice));
            }
            SpanStyle::Code => {
                out.push_str(&format!("<tt>{}</tt>", esc_slice));
            }
        }

        cursor_byte = b_end;
        cursor_utf16 = end_u16;
    }

    if cursor_byte < raw_text.len() {
        out.push_str(&escape_and_autolink_segment(&raw_text[cursor_byte..]));
    }

    out.trim().to_string()
}

/// Extrae el ID de álbum (`grouped_id`), vistas, reacciones, si fue editado y el ID
/// del mensaje respondido.
pub(crate) type MessageInteractions = (
    Option<i64>,
    Option<i32>,
    Vec<(String, i32)>,
    bool,
    Option<MessageId>,
    Option<String>,
);

/// Traduce una reacción TL a la etiqueta que pinta la UI.
fn reaction_label(reaction: &tl::enums::Reaction) -> String {
    match reaction {
        tl::enums::Reaction::Emoji(emoji) => emoji.emoticon.clone(),
        tl::enums::Reaction::CustomEmoji(_) => "✨".to_string(),
        tl::enums::Reaction::Paid => "⭐".to_string(),
        _ => "❤️".to_string(),
    }
}

/// Extrae recuentos y la reacción propia de un bloque `MessageReactions`.
pub(crate) fn summarize_reactions(
    reactions: &tl::enums::MessageReactions,
) -> (Vec<(String, i32)>, Option<String>) {
    let tl::enums::MessageReactions::Reactions(raw) = reactions;
    let my_reaction = raw.recent_reactions.as_ref().and_then(|recent| {
        recent.iter().find_map(|reaction| {
            let tl::enums::MessagePeerReaction::Reaction(peer_reaction) = reaction;
            peer_reaction
                .my
                .then(|| reaction_label(&peer_reaction.reaction))
        })
    });
    let counts = raw
        .results
        .iter()
        .filter_map(|count| {
            let tl::enums::ReactionCount::Count(count) = count;
            (count.count > 0).then(|| (reaction_label(&count.reaction), count.count))
        })
        .collect();
    (counts, my_reaction)
}

pub(crate) fn extract_message_interactions(
    msg: &grammers_client::message::Message,
) -> MessageInteractions {
    let grouped_id = msg.grouped_id();
    let views = msg.view_count();
    let reply_to_id = msg.reply_to_message_id().map(MessageId::from);
    let mut edited = false;
    let mut reactions_vec: Vec<(String, i32)> = Vec::new();
    let mut my_reaction = None;

    #[allow(unreachable_patterns)]
    if let tl::enums::Message::Message(raw_m) = &msg.raw {
        edited = raw_m.edit_date.is_some() && !raw_m.edit_hide;
        if let Some(reactions) = &raw_m.reactions {
            (reactions_vec, my_reaction) = summarize_reactions(reactions);
        }
    }

    if reactions_vec.is_empty()
        && let Some(total_reacts) = msg.reaction_count()
        && total_reacts > 0
    {
        reactions_vec.push(("❤️".to_string(), total_reacts));
    }

    (
        grouped_id,
        views,
        reactions_vec,
        edited,
        reply_to_id,
        my_reaction,
    )
}

pub(crate) fn format_tg_timestamp(iso_str: &str) -> String {
    use jiff::Timestamp;
    use jiff::tz::TimeZone;
    use std::str::FromStr;

    if let Ok(ts) = Timestamp::from_str(iso_str) {
        let local = ts.to_zoned(TimeZone::system());
        return format!(
            "{:02}:{:02} · {:02}/{:02}/{:02}",
            local.hour(),
            local.minute(),
            local.day(),
            local.month(),
            local.year().rem_euclid(100)
        );
    }

    // Fallback para fechas que no sean RFC 3339: mostrar la hora UTC tal cual.
    if iso_str.len() >= 16 {
        let year = iso_str.get(2..4).unwrap_or("");
        let month = iso_str.get(5..7).unwrap_or("");
        let day = iso_str.get(8..10).unwrap_or("");
        let hour = iso_str.get(11..13).unwrap_or("");
        let min_str = iso_str.get(14..16).unwrap_or("00");
        return format!("{hour}:{min_str} · {day}/{month}/{year}");
    }
    "Ahora".to_string()
}

fn chat_id_from_peer(peer: &tl::enums::Peer) -> ChatId {
    ChatId::new(format!("tg_{}", PeerId::from(peer)))
}

/// `random_id` para envíos crudos (reenvíos): único por operación.
fn rand_id() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as i64)
        .unwrap_or(1);
    nanos ^ (nanos >> 17)
}

/// Fecha RFC 3339 actual para mensajes optimistas creados por la UI del motor.
fn now_iso() -> String {
    jiff::Timestamp::now().to_string()
}

fn dialog_peer(peer_ref: &PeerRef) -> tl::enums::InputDialogPeer {
    tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer {
        peer: (*peer_ref).into(),
    })
}

/// Resultado de intentar publicar un archivo multimedia.
///
/// `InProgress` no es un fallo: otra tarea es la propietaria de la descarga y
/// será ella quien emita el evento terminal. Así nadie espera un tiempo fijo ni
/// se pisa el `.part`.
enum DownloadOutcome {
    Downloaded,
    AlreadyReady,
    InProgress,
    Failed,
}

fn media_is_image(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Photo | MediaKind::Sticker)
}

/// Descarga a `.part` y publica solo si el archivo quedó completo y válido.
async fn download_media_atomic(
    client: &Client,
    media: &Media,
    final_path: &Path,
    timeout: Duration,
    kind: MediaKind,
) -> DownloadOutcome {
    if cached_media_is_valid(final_path, media_is_image(kind)) {
        return DownloadOutcome::AlreadyReady;
    }
    let Some(_claim) = claim_download(final_path) else {
        // Otra tarea ya es propietaria de esta ruta. No se duplica ni se espera
        // un tiempo fijo: la propietaria publicará éxito o error para todos.
        return DownloadOutcome::InProgress;
    };
    let Ok(_permit) = download_semaphore().acquire().await else {
        return DownloadOutcome::Failed;
    };
    let part = part_path(final_path);
    let _ = fs::remove_file(&part);
    let completed = matches!(
        tokio::time::timeout(timeout, client.download_media(media, &part)).await,
        Ok(Ok(()))
    );
    if !completed {
        let _ = fs::remove_file(&part);
        return DownloadOutcome::Failed;
    }
    let published = if media_is_image(kind) {
        finalize_image_download(&part, final_path)
    } else {
        finalize_download(&part, final_path)
    };
    if published {
        DownloadOutcome::Downloaded
    } else {
        DownloadOutcome::Failed
    }
}

/// Único camino de publicación: descarga, valida, persiste la ruta y emite
/// siempre un evento terminal (`Downloaded` o `Failed`).
#[allow(clippy::too_many_arguments)]
async fn download_and_publish(
    client: Client,
    media: Media,
    chat_id: ChatId,
    wire_id: i32,
    path: PathBuf,
    kind: MediaKind,
    timeout: Duration,
    event_tx: std_mpsc::Sender<TelegramEvent>,
    storage: Option<Arc<TokioMutex<Storage>>>,
) {
    let outcome = download_media_atomic(&client, &media, &path, timeout, kind).await;
    match outcome {
        DownloadOutcome::Downloaded | DownloadOutcome::AlreadyReady => {
            let msg_id = MessageId::from(wire_id);
            if let Some(storage) = storage {
                let _ = storage
                    .lock()
                    .await
                    .set_message_media_path(&chat_id, &msg_id, &path, kind);
            }
            let _ = event_tx.send(TelegramEvent::MessageMediaDownloaded {
                chat_id,
                msg_id,
                image_path: path,
                media_kind: kind,
            });
        }
        DownloadOutcome::Failed => {
            let _ = event_tx.send(TelegramEvent::MessageMediaDownloadFailed {
                chat_id,
                msg_id: MessageId::from(wire_id),
                reason: "No se pudo descargar el archivo. Revisa la conexión e inténtalo de nuevo."
                    .to_string(),
            });
        }
        DownloadOutcome::InProgress => {}
    }
}

/// Caché de multimedia acotada. Al superarse, se eliminan los archivos más
/// antiguos; evita que un chat con muchos vídeos llene el disco.
const MEDIA_CACHE_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

/// Descargas de avatar en curso. Una sola operación por chat: la segunda
/// petición se ignora y comparte el resultado de la primera.
fn avatar_inflight() -> &'static std::sync::Mutex<HashSet<ChatId>> {
    static INFLIGHT: std::sync::OnceLock<std::sync::Mutex<HashSet<ChatId>>> =
        std::sync::OnceLock::new();
    INFLIGHT.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// Chats sin foto confirmada por el servidor. Evita repetir `resolve_peer` y
/// `photo()` en cada refresco; caduca para recoger cambios de perfil.
fn avatar_missing() -> &'static std::sync::Mutex<HashMap<ChatId, Instant>> {
    static MISSING: std::sync::OnceLock<std::sync::Mutex<HashMap<ChatId, Instant>>> =
        std::sync::OnceLock::new();
    MISSING.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

const AVATAR_MISSING_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const AVATAR_CONCURRENCY: usize = 4;

/// Prioridad en la cola de avatares. El chat abierto siempre va delante del
/// precargado masivo de diálogos.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AvatarPriority {
    High,
    Low,
}

/// Marca el chat como «descarga en curso» y lo libera al terminar el trabajo,
/// también si el worker se cae o el envío a la cola falla.
struct AvatarClaim {
    chat_id: ChatId,
}

impl Drop for AvatarClaim {
    fn drop(&mut self) {
        avatar_inflight()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.chat_id);
    }
}

struct AvatarJob {
    client: Client,
    peer_ref: PeerRef,
    chat_id: ChatId,
    event_tx: std_mpsc::Sender<TelegramEvent>,
    _claim: AvatarClaim,
}

type AvatarSender = tokio_mpsc::UnboundedSender<AvatarJob>;

/// Colas acotadas por concurrencia real: no se crea una tarea por avatar, solo
/// `AVATAR_CONCURRENCY` workers que consumen dos canales (alta y baja prioridad).
fn avatar_queues() -> &'static (AvatarSender, AvatarSender) {
    static QUEUES: std::sync::OnceLock<(AvatarSender, AvatarSender)> = std::sync::OnceLock::new();
    QUEUES.get_or_init(|| {
        let (high_tx, high_rx) = tokio_mpsc::unbounded_channel::<AvatarJob>();
        let (low_tx, low_rx) = tokio_mpsc::unbounded_channel::<AvatarJob>();
        let high_rx = Arc::new(TokioMutex::new(high_rx));
        let low_rx = Arc::new(TokioMutex::new(low_rx));
        for _ in 0..AVATAR_CONCURRENCY {
            let high_rx = Arc::clone(&high_rx);
            let low_rx = Arc::clone(&low_rx);
            tokio::spawn(async move {
                loop {
                    // `biased` asegura que un avatar del chat abierto no queda
                    // detrás de la precarga de 500 diálogos.
                    let next = {
                        let high = Arc::clone(&high_rx);
                        let low = Arc::clone(&low_rx);
                        tokio::select! {
                            biased;
                            job = async move { high.lock().await.recv().await } => job,
                            job = async move { low.lock().await.recv().await } => job,
                        }
                    };
                    let Some(job) = next else {
                        break;
                    };
                    process_avatar_job(job).await;
                }
            });
        }
        (high_tx, low_tx)
    })
}

async fn process_avatar_job(job: AvatarJob) {
    let AvatarJob {
        client,
        peer_ref,
        chat_id,
        event_tx,
        _claim,
    } = job;
    let avatar_path = PersistedConfig::avatars_dir().join(format!("{}.jpg", chat_id));

    // Un archivo publicado válido se reutiliza; uno vacío o corrupto se elimina
    // y se vuelve a descargar en esta misma pasada.
    if cached_media_is_valid(&avatar_path, true) {
        avatar_missing()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&chat_id);
        let _ = event_tx.send(TelegramEvent::AvatarDownloaded {
            chat_id,
            avatar_path,
        });
        return;
    }

    let peer =
        match tokio::time::timeout(Duration::from_secs(10), client.resolve_peer(peer_ref)).await {
            Ok(Ok(peer)) => peer,
            // Fallo de red o timeout: no se marca como «sin foto» para poder
            // reintentarlo en el siguiente refresco.
            _ => return,
        };

    let Some(photo) = (match tokio::time::timeout(Duration::from_secs(10), peer.photo(false)).await
    {
        Ok(Ok(photo)) => photo,
        _ => return,
    }) else {
        avatar_missing()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(chat_id, Instant::now());
        return;
    };

    let part = part_path(&avatar_path);
    let _ = fs::remove_file(&part);
    let downloaded = matches!(
        tokio::time::timeout(
            Duration::from_secs(20),
            client.download_media(&photo, &part)
        )
        .await,
        Ok(Ok(()))
    );
    if downloaded && finalize_image_download(&part, &avatar_path) {
        avatar_missing()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&chat_id);
        let _ = event_tx.send(TelegramEvent::AvatarDownloaded {
            chat_id,
            avatar_path,
        });
    } else {
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&avatar_path);
    }
}

/// Descarga (o repara) el avatar de un peer. Usa `resolve_peer` en lugar de
/// recorrer la lista completa de diálogos, así funciona también con chats que
/// no estaban en la primera página.
fn spawn_avatar_download(
    client: Client,
    peer_ref: PeerRef,
    chat_id: ChatId,
    event_tx: std_mpsc::Sender<TelegramEvent>,
    priority: AvatarPriority,
) {
    let avatar_path = PersistedConfig::avatars_dir().join(format!("{}.jpg", chat_id));
    if cached_media_is_valid(&avatar_path, true) {
        let _ = event_tx.send(TelegramEvent::AvatarDownloaded {
            chat_id,
            avatar_path,
        });
        return;
    }

    {
        let mut missing = avatar_missing()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(at) = missing.get(&chat_id) {
            if at.elapsed() < AVATAR_MISSING_TTL {
                return;
            }
            missing.remove(&chat_id);
        }
    }

    {
        let mut inflight = avatar_inflight()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !inflight.insert(chat_id.clone()) {
            return;
        }
    }

    let job = AvatarJob {
        client,
        peer_ref,
        chat_id: chat_id.clone(),
        event_tx,
        _claim: AvatarClaim { chat_id },
    };
    let (high, low) = avatar_queues();
    let sent = if priority == AvatarPriority::High {
        high.send(job)
    } else {
        low.send(job)
    };
    // Si el envío falla, el `AvatarJob` devuelto se descarta y su `AvatarClaim`
    // libera el chat para un intento posterior.
    let _ = sent;
}

/// Lee el `pinned_msg_id` del diálogo. Es la única fuente fiable: el booleano
/// `Dialog.pinned` indica que el chat está fijado en la lista, no qué mensaje.
async fn fetch_pinned_message_id(client: &Client, peer_ref: &PeerRef) -> Option<i32> {
    use grammers_client::session::types::PeerKind;
    match peer_ref.id.kind() {
        PeerKind::User => {
            let input_user: tl::enums::InputUser = peer_ref.into();
            let result = client
                .invoke(&tl::functions::users::GetFullUser { id: input_user })
                .await
                .ok()?;
            match result {
                tl::enums::users::UserFull::Full(full) => match full.full_user {
                    tl::enums::UserFull::Full(user) => user.pinned_msg_id,
                },
            }
        }
        PeerKind::Chat => {
            let chat_id = peer_ref.id.bare_id_unchecked();
            let result = client
                .invoke(&tl::functions::messages::GetFullChat { chat_id })
                .await
                .ok()?;
            match result {
                tl::enums::messages::ChatFull::Full(full) => match full.full_chat {
                    tl::enums::ChatFull::Full(chat) => chat.pinned_msg_id,
                    _ => None,
                },
            }
        }
        PeerKind::Channel => {
            let channel: tl::enums::InputChannel = peer_ref.into();
            let result = client
                .invoke(&tl::functions::channels::GetFullChannel { channel })
                .await
                .ok()?;
            match result {
                tl::enums::messages::ChatFull::Full(full) => match full.full_chat {
                    tl::enums::ChatFull::ChannelFull(channel) => channel.pinned_msg_id,
                    _ => None,
                },
            }
        }
    }
}

/// Recupera todos los mensajes fijados y una previsualización real de cada uno.
/// La búsqueda con `InputMessagesFilterPinned` funciona aunque el mensaje ya no
/// esté en el historial reciente.
async fn fetch_pinned_messages(
    client: &Client,
    peer_ref: &PeerRef,
    chat_id: &ChatId,
    msg_cache: &MessageCache,
) -> Vec<(i32, String)> {
    let mut iterator = client
        .search_messages(*peer_ref)
        .filter(tl::enums::MessagesFilter::InputMessagesFilterPinned);
    let mut pins = Vec::new();
    let mut scanned = 0usize;
    while scanned < 30 && pins.len() < 10 {
        match tokio::time::timeout(Duration::from_secs(6), iterator.next()).await {
            Ok(Ok(Some(message))) => {
                scanned += 1;
                // Navegación y descarga manual reutilizan este mensaje sin volver
                // a pedirlo a Telegram.
                msg_cache
                    .lock()
                    .await
                    .insert((chat_id.clone(), message.id()), message.clone());
                let (mock, _) = build_mock_message_from_tg(&message, "Contacto", None);
                let preview = single_line_preview(&mock.preview_text);
                let preview = if preview.is_empty() {
                    "Multimedia".to_string()
                } else {
                    preview
                };
                pins.push((message.id(), preview));
            }
            _ => break,
        }
    }
    if pins.is_empty()
        && let Some(id) = fetch_pinned_message_id(client, peer_ref).await
    {
        pins.push((id, "Mensaje fijado".to_string()));
    }
    pins
}

/// Construye un `MockMessage` reutilizando el archivo de caché si ya existe y
/// es válido. Se usa para búsqueda y contexto: no inaugura descargas en
/// segundo plano, pero el botón de reintento sigue disponible en la tarjeta.
fn mock_with_cached_media(
    msg: &grammers_client::message::Message,
    chat_id: &ChatId,
) -> MockMessage {
    let (_, _, dl_kind) = describe_message_text_and_media(msg);
    let kind = media_kind_from_downloadable(dl_kind);
    let path = PersistedConfig::media_dir().join(format!(
        "{}_{}.{}",
        chat_id,
        msg.id(),
        media_extension(dl_kind)
    ));
    let existing = cached_media_is_valid(&path, media_is_image(kind)).then_some(path);
    build_mock_message_from_tg(msg, "Contacto", existing).0
}

/// Recupera una ventana de mensajes alrededor de `target_id` y la entrega ya
/// ordenada y sin duplicados. Si el mensaje fue borrado, informa el error en
/// vez de inventar una cronología.
async fn load_message_context(
    client: &Client,
    peer_ref: PeerRef,
    chat_id: ChatId,
    target_id: i32,
    msg_cache: &MessageCache,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
) {
    const CONTEXT_BEFORE: usize = 25;
    const CONTEXT_AFTER: usize = 10;

    let target = match tokio::time::timeout(
        Duration::from_secs(15),
        client.get_messages_by_id(peer_ref, &[target_id]),
    )
    .await
    {
        Ok(Ok(mut messages)) => messages.pop().flatten(),
        _ => None,
    };
    let Some(target) = target else {
        let _ = event_tx.send(TelegramEvent::MessageNavigationFailed {
            chat_id,
            msg_id: MessageId::from(target_id),
            reason: "El mensaje fijado ya no existe o no se pudo recuperar.".to_string(),
        });
        return;
    };
    msg_cache
        .lock()
        .await
        .insert((chat_id.clone(), target_id), target.clone());

    let mut messages = vec![mock_with_cached_media(&target, &chat_id)];

    // Mensajes anteriores (el iterador va de más nuevo a más antiguo).
    let mut older = client
        .iter_messages(peer_ref)
        .offset_id(target_id.saturating_add(1))
        .limit(CONTEXT_BEFORE);
    for _ in 0..CONTEXT_BEFORE {
        match tokio::time::timeout(Duration::from_secs(10), older.next()).await {
            Ok(Ok(Some(msg))) => {
                let id = msg.id();
                if id == target_id {
                    continue;
                }
                msg_cache
                    .lock()
                    .await
                    .insert((chat_id.clone(), id), msg.clone());
                messages.push(mock_with_cached_media(&msg, &chat_id));
            }
            _ => break,
        }
    }

    // Mensajes posteriores al objetivo (los más recientes del chat).
    let mut newer = client.iter_messages(peer_ref).limit(CONTEXT_AFTER + 1);
    for _ in 0..=CONTEXT_AFTER {
        match tokio::time::timeout(Duration::from_secs(10), newer.next()).await {
            Ok(Ok(Some(msg))) => {
                let id = msg.id();
                if id <= target_id {
                    continue;
                }
                msg_cache
                    .lock()
                    .await
                    .insert((chat_id.clone(), id), msg.clone());
                messages.push(mock_with_cached_media(&msg, &chat_id));
            }
            _ => break,
        }
    }

    messages.sort_by(|a, b| a.id.cmp(&b.id));
    messages.dedup_by(|a, b| a.id == b.id);

    let _ = event_tx.send(TelegramEvent::MessageContextLoaded {
        chat_id,
        messages,
        target_id: MessageId::from(target_id),
    });
}

/// Búsqueda remota en todo el historial del chat. La UI conserva los resultados
/// locales al instante; estos llegan después y se fusionan por ID.
async fn search_messages_remote(
    client: &Client,
    peer_ref: PeerRef,
    chat_id: ChatId,
    query: String,
    generation: u64,
    msg_cache: &MessageCache,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
) {
    const MAX_RESULTS: usize = 40;
    let mut iterator = client
        .search_messages(peer_ref)
        .query(&query)
        .limit(MAX_RESULTS);
    let mut messages = Vec::new();
    for _ in 0..MAX_RESULTS {
        match tokio::time::timeout(Duration::from_secs(12), iterator.next()).await {
            Ok(Ok(Some(msg))) => {
                let id = msg.id();
                msg_cache
                    .lock()
                    .await
                    .insert((chat_id.clone(), id), msg.clone());
                messages.push(mock_with_cached_media(&msg, &chat_id));
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                let _ = event_tx.send(TelegramEvent::MessageSearchFailed {
                    chat_id,
                    query,
                    generation,
                    reason: format!("La búsqueda falló: {error}"),
                });
                return;
            }
            Err(_) => {
                let _ = event_tx.send(TelegramEvent::MessageSearchFailed {
                    chat_id,
                    query,
                    generation,
                    reason: "La búsqueda tardó demasiado. Inténtalo de nuevo.".to_string(),
                });
                return;
            }
        }
    }
    messages.sort_by(|a, b| a.id.cmp(&b.id));
    messages.dedup_by(|a, b| a.id == b.id);
    let _ = event_tx.send(TelegramEvent::MessageSearchResults {
        chat_id,
        query,
        generation,
        messages,
    });
}

pub(crate) async fn sync_dialog_read_states(
    client: &Client,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
) {
    let mut dialogs = client.iter_dialogs();
    let mut states = Vec::new();
    let mut count = 0usize;

    while count < 35 {
        match tokio::time::timeout(Duration::from_secs(6), dialogs.next()).await {
            Ok(Ok(Some(dialog))) => {
                let chat_id = ChatId::new(format!("tg_{}", dialog.peer_id()));
                #[allow(unreachable_patterns)]
                if let tl::enums::Dialog::Dialog(d) = &dialog.raw {
                    let unread = d.unread_count.max(0) as u32;
                    states.push((
                        chat_id,
                        unread,
                        d.read_inbox_max_id as i64,
                        d.read_outbox_max_id as i64,
                    ));
                }
                count += 1;
            }
            _ => break,
        }
    }

    if !states.is_empty() {
        let _ = event_tx.send(TelegramEvent::ReadStatesSynced(states));
    }
}

pub(crate) fn spawn_realtime_updates_task(
    client: Client,
    mut stream: grammers_client::client::UpdateStream,
    event_tx: std_mpsc::Sender<TelegramEvent>,
    msg_cache: Arc<TokioMutex<HashMap<(ChatId, i32), grammers_client::message::Message>>>,
    cmd_tx: tokio_mpsc::UnboundedSender<TelegramCommand>,
    storage: Option<Arc<TokioMutex<Storage>>>,
) {
    tokio::spawn(async move {
        let mut last_read_sync = Instant::now() - Duration::from_secs(10);
        let mut periodic_tick = tokio::time::interval(Duration::from_secs(6));
        periodic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                upd_res = stream.next() => {
                    match upd_res {
                        Ok(update) => {
                            let is_other_update = !matches!(
                                update,
                                Update::NewMessage(_) | Update::MessageEdited(_)
                            );
                            handle_realtime_update(
                                update,
                                &client,
                                &event_tx,
                                &msg_cache,
                                &cmd_tx,
                                &storage,
                            )
                            .await;

                            if is_other_update && last_read_sync.elapsed() >= Duration::from_millis(900) {
                                last_read_sync = Instant::now();
                                let c_sync = client.clone();
                                let tx_sync = event_tx.clone();
                                tokio::spawn(async move {
                                    sync_dialog_read_states(&c_sync, &tx_sync).await;
                                });
                            }
                        }
                        Err(e) => {
                            let _ = event_tx.send(TelegramEvent::OperationError(format!(
                                "Se perdió el canal de actualizaciones de Telegram: {e}. Reconectando…"
                            )));
                            let _ = cmd_tx.send(TelegramCommand::Reconnect);
                            break;
                        }
                    }
                }
                _ = periodic_tick.tick() => {
                    if last_read_sync.elapsed() >= Duration::from_secs(5) {
                        last_read_sync = Instant::now();
                        sync_dialog_read_states(&client, &event_tx).await;
                    }
                }
            }
        }
    });
}

pub(crate) async fn handle_realtime_update(
    update: Update,
    client: &Client,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
    msg_cache: &Arc<TokioMutex<HashMap<(ChatId, i32), grammers_client::message::Message>>>,
    cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    storage: &Option<Arc<TokioMutex<Storage>>>,
) {
    let is_new_message = matches!(&update, Update::NewMessage(_));
    match update {
        Update::NewMessage(msg) | Update::MessageEdited(msg) => {
            let chat_id = ChatId::new(format!("tg_{}", msg.peer_id()));
            let msg_id = msg.id();
            let contact_name = msg
                .peer()
                .map(|peer| match peer {
                    grammers_client::peer::Peer::User(user) => {
                        let full = user.full_name();
                        if full.trim().is_empty() {
                            "Telegram".to_string()
                        } else {
                            full.trim().to_string()
                        }
                    }
                    other => other
                        .name()
                        .map(|name| name.trim().to_string())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| "Telegram".to_string()),
                })
                .unwrap_or_else(|| "Telegram".to_string());

            // Un chat puede aparecer por un mensaje entrante sin haber estado en
            // la primera página de diálogos. Se registra para poder pedir avatar.
            if let Some(peer) = msg.peer() {
                if let Some(presence) = presence_from_peer(peer) {
                    let _ = event_tx.send(TelegramEvent::PresenceUpdated {
                        chat_id: chat_id.clone(),
                        presence,
                    });
                }
                if is_new_message && let Ok(Some(peer_ref)) = peer.to_ref().await {
                    let _ = cmd_tx.send(TelegramCommand::RegisterPeer {
                        chat_id: chat_id.clone(),
                        peer_ref,
                    });
                }
            }

            msg_cache
                .lock()
                .await
                .insert((chat_id.clone(), msg_id), (*msg).clone());

            let (mut mock_msg, dl_kind) = build_mock_message_from_tg(&msg, &contact_name, None);
            let is_ephemeral = mock_msg.ttl_seconds.is_some();
            let size = downloadable_size(&msg);
            let mut auto_media = None;
            if !is_ephemeral
                && should_auto_download(dl_kind, size)
                && let Some(media) = msg.media()
            {
                mock_msg.media_state = MediaDownloadState::Queued;
                auto_media = Some(media);
            }

            let _ = event_tx.send(TelegramEvent::IncomingMessage {
                chat_id: chat_id.clone(),
                contact_name,
                message: mock_msg,
            });

            if let Some(media) = auto_media {
                let ext = media_extension(dl_kind);
                let kind = media_kind_from_downloadable(dl_kind);
                let media_path =
                    PersistedConfig::media_dir().join(format!("{}_{}.{}", chat_id, msg_id, ext));
                tokio::spawn(download_and_publish(
                    client.clone(),
                    media,
                    chat_id,
                    msg_id,
                    media_path,
                    kind,
                    Duration::from_secs(90),
                    event_tx.clone(),
                    storage.clone(),
                ));
            }
        }
        Update::MessageDeleted(deletion) => {
            let ids = deletion.messages().to_vec();
            let channel_chat = deletion.channel_id().map(|channel_id| {
                ChatId::new(format!("tg_{}", PeerId::channel_unchecked(channel_id)))
            });

            let mut by_chat: HashMap<ChatId, Vec<MessageId>> = HashMap::new();
            {
                let mut cache = msg_cache.lock().await;
                let stale: Vec<(ChatId, i32)> = cache
                    .keys()
                    .filter(|(chat_id, message_id)| {
                        ids.contains(message_id)
                            || channel_chat.as_ref().is_some_and(|cid| cid == chat_id)
                    })
                    .cloned()
                    .collect();
                for key in stale {
                    if let Some(_msg) = cache.remove(&key) {
                        by_chat
                            .entry(key.0)
                            .or_default()
                            .push(MessageId::from(key.1));
                    }
                }
            }
            if let Some(chat_id) = channel_chat
                && !by_chat.contains_key(&chat_id)
            {
                by_chat.insert(chat_id, ids.iter().map(|id| MessageId::from(*id)).collect());
            }
            for (chat_id, mut msg_ids) in by_chat {
                msg_ids.sort();
                msg_ids.dedup();
                for msg_id in &msg_ids {
                    for ext in ["jpg", "webp", "mp4", "m4a", "ogg", "bin"] {
                        remove_cached_file(
                            &PersistedConfig::media_dir()
                                .join(format!("{}_{}.{}", chat_id, msg_id, ext)),
                        );
                    }
                }
                let _ = event_tx.send(TelegramEvent::MessagesDeleted { chat_id, msg_ids });
            }
        }
        Update::Raw(raw) => match raw.raw {
            tl::enums::Update::DialogPinned(update) => {
                if let tl::enums::DialogPeer::Peer(peer) = update.peer {
                    let _ = event_tx.send(TelegramEvent::ChatPinned {
                        chat_id: chat_id_from_peer(&peer.peer),
                        pinned: update.pinned,
                    });
                }
            }
            tl::enums::Update::PinnedDialogs(update) => {
                let mut pinned = Vec::new();
                if let Some(order) = update.order {
                    for peer in order {
                        if let tl::enums::DialogPeer::Peer(peer) = peer {
                            pinned.push(chat_id_from_peer(&peer.peer));
                        }
                    }
                }
                let _ = event_tx.send(TelegramEvent::PinnedDialogsSynced(pinned));
            }
            tl::enums::Update::ReadHistoryOutbox(update) => {
                let _ = event_tx.send(TelegramEvent::OutboxRead {
                    chat_id: chat_id_from_peer(&update.peer),
                    max_id: update.max_id as i64,
                });
            }
            tl::enums::Update::ReadChannelOutbox(update) => {
                let _ = event_tx.send(TelegramEvent::OutboxRead {
                    chat_id: ChatId::new(format!(
                        "tg_{}",
                        PeerId::channel_unchecked(update.channel_id)
                    )),
                    max_id: update.max_id as i64,
                });
            }
            tl::enums::Update::DialogUnreadMark(update) => {
                if let tl::enums::DialogPeer::Peer(peer) = update.peer {
                    let chat_id = chat_id_from_peer(&peer.peer);
                    if update.unread {
                        let _ = event_tx.send(TelegramEvent::UnreadMarked { chat_id });
                    } else {
                        let _ = event_tx
                            .send(TelegramEvent::ReadStatesSynced(vec![(chat_id, 0, 0, 0)]));
                    }
                }
            }
            tl::enums::Update::FolderPeers(update) => {
                for folder_peer in update.folder_peers {
                    let tl::enums::FolderPeer::Peer(folder_peer) = folder_peer;
                    let _ = event_tx.send(TelegramEvent::ChatArchived {
                        chat_id: chat_id_from_peer(&folder_peer.peer),
                        archived: folder_peer.folder_id == 1,
                    });
                }
            }
            tl::enums::Update::PinnedMessages(update) => {
                let chat_id = chat_id_from_peer(&update.peer);
                let msg_id = update
                    .pinned
                    .then(|| update.messages.first().copied())
                    .flatten()
                    .map(MessageId::from);
                let _ = event_tx.send(TelegramEvent::PinnedMessageSynced {
                    chat_id,
                    msg_id,
                    preview: None,
                });
            }
            tl::enums::Update::PinnedChannelMessages(update) => {
                let chat_id = ChatId::new(format!(
                    "tg_{}",
                    PeerId::channel_unchecked(update.channel_id)
                ));
                let msg_id = update
                    .pinned
                    .then(|| update.messages.first().copied())
                    .flatten()
                    .map(MessageId::from);
                let _ = event_tx.send(TelegramEvent::PinnedMessageSynced {
                    chat_id,
                    msg_id,
                    preview: None,
                });
            }
            tl::enums::Update::ChannelTooLong(update) => {
                let _ = event_tx.send(TelegramEvent::HistoryReloadRequested {
                    chat_id: ChatId::new(format!(
                        "tg_{}",
                        PeerId::channel_unchecked(update.channel_id)
                    )),
                });
            }
            tl::enums::Update::ChannelAvailableMessages(update) => {
                let _ = event_tx.send(TelegramEvent::HistoryTruncated {
                    chat_id: ChatId::new(format!(
                        "tg_{}",
                        PeerId::channel_unchecked(update.channel_id)
                    )),
                    before_id: update.available_min_id as i64,
                });
            }
            tl::enums::Update::UserStatus(update) => {
                let presence = match update.status {
                    tl::enums::UserStatus::Online(status) => Some(Presence::Online {
                        expires_at: Some(i64::from(status.expires) * 1000),
                    }),
                    tl::enums::UserStatus::Offline(status) => Some(Presence::Offline {
                        at: i64::from(status.was_online) * 1000,
                    }),
                    tl::enums::UserStatus::Recently(_) => Some(Presence::Recently),
                    tl::enums::UserStatus::LastWeek(_) => Some(Presence::LastWeek),
                    tl::enums::UserStatus::LastMonth(_) => Some(Presence::LastMonth),
                    tl::enums::UserStatus::Empty => Some(Presence::Unknown),
                };
                if let Some(presence) = presence {
                    let _ = event_tx.send(TelegramEvent::PresenceUpdated {
                        chat_id: ChatId::new(format!(
                            "tg_{}",
                            PeerId::user_unchecked(update.user_id)
                        )),
                        presence,
                    });
                }
            }
            tl::enums::Update::MessageReactions(update) => {
                let (reactions, my_reaction) = summarize_reactions(&update.reactions);
                let _ = event_tx.send(TelegramEvent::MessageReactionsUpdated {
                    chat_id: chat_id_from_peer(&update.peer),
                    msg_id: MessageId::from(update.msg_id),
                    reactions,
                    my_reaction,
                });
            }
            _ => {}
        },
        _ => {}
    }
}

/// Número máximo de diálogos que se piden en la primera sincronización. Lo que
/// quede fuera se resuelve bajo demanda al abrir el chat o al recibir un mensaje.
const MAX_INITIAL_DIALOGS: usize = 500;

pub(crate) async fn sync_telegram_dialogs(
    client: &Client,
    peer_map: &mut HashMap<ChatId, PeerRef>,
    msg_cache: &Arc<TokioMutex<HashMap<(ChatId, i32), grammers_client::message::Message>>>,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
    _storage: &Option<Arc<TokioMutex<Storage>>>,
) {
    let mut dialogs = client.iter_dialogs();
    let mut sessions = Vec::new();
    let mut peers_for_avatars = Vec::new();
    let mut count = 0usize;

    while count < MAX_INITIAL_DIALOGS {
        match tokio::time::timeout(Duration::from_secs(12), dialogs.next()).await {
            Ok(Ok(Some(dialog))) => {
                let peer = dialog.peer().clone();
                let peer_ref = dialog.peer_ref();
                let peer_id = dialog.peer_id();
                let chat_id = ChatId::new(format!("tg_{}", peer_id));

                let contact_name = match &peer {
                    grammers_client::peer::Peer::User(user) => {
                        let full = user.full_name();
                        if full.trim().is_empty() {
                            format!("Telegram {}", peer_id)
                        } else {
                            full.trim().to_string()
                        }
                    }
                    other => other
                        .name()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Telegram {}", peer_id)),
                };
                let presence = presence_from_peer(&peer);

                peer_map.insert(chat_id.clone(), peer_ref);

                #[allow(unreachable_patterns)]
                let (
                    unread_count,
                    read_inbox_max_id,
                    read_outbox_max_id,
                    category,
                    archived,
                    muted,
                    mute_until,
                    folder_id,
                    pinned,
                ) = match &dialog.raw {
                    tl::enums::Dialog::Dialog(d) => {
                        let unread = d.unread_count.max(0) as u32;
                        let cat = match d.peer {
                            tl::enums::Peer::User(_) => ChatCategory::Direct,
                            tl::enums::Peer::Chat(_) | tl::enums::Peer::Channel(_) => {
                                ChatCategory::GroupOrChannel
                            }
                        };
                        let (silent, until) = match &d.notify_settings {
                            tl::enums::PeerNotifySettings::Settings(s) => {
                                let until = s.mute_until.filter(|until| *until > 0);
                                (s.silent == Some(true), until)
                            }
                            _ => (false, None),
                        };
                        // `folder_id = 1` es la carpeta de archivados de Telegram;
                        // el resto de carpetas son filtros personalizados y no archivan.
                        let is_archived = d.folder_id == Some(1);
                        (
                            unread,
                            d.read_inbox_max_id as i64,
                            d.read_outbox_max_id as i64,
                            cat,
                            is_archived,
                            silent || until.is_some(),
                            until.map(|seconds| i64::from(seconds) * 1000),
                            d.folder_id,
                            d.pinned,
                        )
                    }
                    _ => (
                        0,
                        0,
                        0,
                        ChatCategory::Direct,
                        false,
                        false,
                        None,
                        None,
                        false,
                    ),
                };

                let mut messages = Vec::new();
                if let Some(last) = &dialog.last_message {
                    msg_cache
                        .lock()
                        .await
                        .insert((chat_id.clone(), last.id()), last.clone());
                    let (mock_msg, _) = build_mock_message_from_tg(last, &contact_name, None);
                    messages.push(mock_msg);
                }

                let cached_avatar = PersistedConfig::avatars_dir().join(format!("{}.jpg", chat_id));
                let existing_avatar = if is_renderable_image_file(&cached_avatar) {
                    Some(cached_avatar)
                } else {
                    peers_for_avatars.push((chat_id.clone(), peer_ref));
                    None
                };

                sessions.push(ChatSession {
                    id: chat_id.clone(),
                    contact_name: contact_name.clone(),
                    initials: compute_initials(&contact_name),
                    service_name: "Telegram".to_string(),
                    service_badge: "T".to_string(),
                    service_css_class: "service-telegram".to_string(),
                    avatar_color_class: pick_avatar_color_class(&chat_id),
                    avatar_path: existing_avatar,
                    unread_count,
                    pinned,
                    pinned_msg_id: None,
                    pinned_preview: None,
                    pinned_messages: Vec::new(),
                    read_inbox_max_id,
                    read_outbox_max_id,
                    unread_divider_max_id: if unread_count > 0 && read_inbox_max_id > 0 {
                        Some(read_inbox_max_id)
                    } else {
                        None
                    },
                    forced_unread: false,
                    dismissed: false,
                    history_loaded: false,
                    category,
                    archived,
                    muted,
                    mute_until,
                    folder_id,
                    presence,
                    messages,
                });

                count += 1;
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                let _ = event_tx.send(TelegramEvent::OperationError(format!(
                    "Aviso al cargar diálogos: {}",
                    e
                )));
                break;
            }
            Err(_) => {
                let _ = event_tx.send(TelegramEvent::OperationError(
                    "Tiempo de espera agotado cargando lista de diálogos.".to_string(),
                ));
                break;
            }
        }
    }

    let direct_count = sessions
        .iter()
        .filter(|s| s.matches_tab(CenterTab::Direct))
        .count();
    let total_count = sessions.len();
    let _ = event_tx.send(TelegramEvent::DialogsLoaded(sessions));
    let _ = event_tx.send(TelegramEvent::Connected {
        status_text: format!(
            "✅ Conectado a Telegram · {} privados activos ({} totales)",
            direct_count, total_count
        ),
    });

    let client_av = client.clone();
    let tx_av = event_tx.clone();
    tokio::spawn(async move {
        for (chat_id, peer_ref) in peers_for_avatars {
            spawn_avatar_download(
                client_av.clone(),
                peer_ref,
                chat_id,
                tx_av.clone(),
                AvatarPriority::Low,
            );
        }
    });
}

type MessageCache = Arc<TokioMutex<HashMap<(ChatId, i32), grammers_client::message::Message>>>;
type TelegramUpdateStream = grammers_client::client::UpdateStream;

/// Resultado de una respuesta `auth.LoginToken` del servidor.
enum QrOutcome {
    /// Hay un token nuevo que debe dibujarse y renovarse antes de su caducidad.
    Show(tl::types::auth::LoginToken),
    /// La cuenta tiene 2FA activa: se pide solo la contraseña, nunca un código SMS.
    PasswordPending,
    Authorized,
    Failed(String),
}

/// Interpreta `auth.exportLoginToken` / `auth.importLoginToken` según el protocolo QR.
/// Si hay cambio de DC, Telegram devuelve `loginTokenMigrateTo` y hay que importar el token
/// en ese data center antes de continuar. También hay que mover `home_dc` a ese centro:
/// las siguientes llamadas (`account.getPassword`, `auth.checkPassword`, `get_me`) usan
/// `home_dc`, y si se quedan en el DC original el login falla o pide la contraseña allí.
async fn resolve_login_token(
    client: &Client,
    session: &MemorySession,
    token: tl::enums::auth::LoginToken,
) -> QrOutcome {
    match token {
        tl::enums::auth::LoginToken::Token(token) => QrOutcome::Show(token),
        tl::enums::auth::LoginToken::MigrateTo(migration) => {
            import_login_token_in_dc(client, session, migration.dc_id, migration.token).await
        }
        tl::enums::auth::LoginToken::Success(success) => match success.authorization {
            tl::enums::auth::Authorization::Authorization(auth) => {
                if auth.setup_password_required {
                    QrOutcome::Failed(
                        "Tu cuenta debe configurar una contraseña 2FA desde la app oficial de Telegram antes de vincular Silfo.".to_string(),
                    )
                } else {
                    QrOutcome::Authorized
                }
            }
            tl::enums::auth::Authorization::SignUpRequired(_) => QrOutcome::Failed(
                "Esta cuenta no existe todavía en Telegram. Crea la cuenta con la app oficial y vuelve a escanear.".to_string(),
            ),
        },
    }
}

/// Cambia el DC principal de la sesión. Sin esto, un login que migra de DC
/// consultaría la contraseña 2FA y el usuario en el centro de datos equivocado.
async fn switch_home_dc(session: &MemorySession, dc_id: i32) -> Result<(), String> {
    session.set_home_dc_id(dc_id).await.map_err(|e| {
        format!("No se pudo cambiar la sesión de Telegram al centro de datos {dc_id}: {e}")
    })
}

/// Clasifica el error de `auth.importLoginToken`: el 401 de 2FA no es un fallo,
/// es el paso previo a pedir la contraseña.
fn import_error_outcome(err: &grammers_client::InvocationError, dc_id: i32) -> QrOutcome {
    if err.is("SESSION_PASSWORD_NEEDED") {
        QrOutcome::PasswordPending
    } else {
        QrOutcome::Failed(format!(
            "No se pudo confirmar el acceso en el centro de datos {dc_id}: {err}"
        ))
    }
}

/// Se devuelve un future en caja para romper la recursión entre la importación y la
/// resolución del token (un `async fn` recursivo no tiene tamaño finito).
fn import_login_token_in_dc<'a>(
    client: &'a Client,
    session: &'a MemorySession,
    dc_id: i32,
    token: Vec<u8>,
) -> Pin<Box<dyn Future<Output = QrOutcome> + Send + 'a>> {
    Box::pin(async move {
        match client
            .invoke_in_dc(dc_id, &tl::functions::auth::ImportLoginToken { token })
            .await
        {
            Ok(next) => match switch_home_dc(session, dc_id).await {
                Ok(()) => resolve_login_token(client, session, next).await,
                Err(message) => QrOutcome::Failed(message),
            },
            Err(e) => match import_error_outcome(&e, dc_id) {
                // 401 esperado cuando la cuenta tiene 2FA: la sesión ya está autorizada
                // a medias y el siguiente paso es pedir la contraseña.
                QrOutcome::PasswordPending => match switch_home_dc(session, dc_id).await {
                    Ok(()) => QrOutcome::PasswordPending,
                    Err(message) => QrOutcome::Failed(message),
                },
                other => other,
            },
        }
    })
}

async fn export_qr_token(
    client: &Client,
    session: &MemorySession,
    creds: &TelegramApiCredentials,
) -> QrOutcome {
    match client
        .invoke(&tl::functions::auth::ExportLoginToken {
            api_id: creds.api_id,
            api_hash: creds.api_hash.clone(),
            except_ids: Vec::new(),
        })
        .await
    {
        Ok(token) => resolve_login_token(client, session, token).await,
        Err(e) if e.is("SESSION_PASSWORD_NEEDED") => QrOutcome::PasswordPending,
        Err(e) => QrOutcome::Failed(format!("Telegram no pudo generar el código QR: {e}")),
    }
}

async fn fetch_password_token(client: &Client) -> Option<PasswordToken> {
    let password: tl::types::account::Password = client
        .invoke(&tl::functions::account::GetPassword {})
        .await
        .ok()?
        .into();
    Some(PasswordToken::new(password))
}

async fn start_realtime_and_sync(
    client: &Client,
    stream_opt: &mut Option<TelegramUpdateStream>,
    peer_map: &mut HashMap<ChatId, PeerRef>,
    msg_cache: &MessageCache,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
    cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    storage: &Option<Arc<TokioMutex<Storage>>>,
) {
    if let Some(stream) = stream_opt.take() {
        spawn_realtime_updates_task(
            client.clone(),
            stream,
            event_tx.clone(),
            Arc::clone(msg_cache),
            cmd_tx.clone(),
            storage.clone(),
        );
    }
    sync_telegram_dialogs(client, peer_map, msg_cache, event_tx, storage).await;
}

/// Aplica el resultado del QR a la sesión. Devuelve `true` cuando ya está autorizada.
#[allow(clippy::too_many_arguments)]
async fn apply_qr_outcome(
    outcome: QrOutcome,
    client: &Client,
    cmd_tx: &tokio_mpsc::UnboundedSender<TelegramCommand>,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
    session: Option<&Arc<MemorySession>>,
    storage: &Option<Arc<TokioMutex<Storage>>>,
    generation: u64,
    stream_opt: &mut Option<TelegramUpdateStream>,
    peer_map: &mut HashMap<ChatId, PeerRef>,
    msg_cache: &MessageCache,
    pending_password_token: &mut Option<PasswordToken>,
    qr_active: &mut bool,
) -> bool {
    match outcome {
        QrOutcome::Show(token) => {
            match qr_payload(&token.token, token.expires) {
                Ok(payload) => {
                    let _ = event_tx.send(TelegramEvent::QrReady {
                        url: payload.url,
                        svg: payload.svg,
                        valid_for: payload.valid_for,
                    });
                    let tx = cmd_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(refresh_delay(payload.valid_for)).await;
                        let _ = tx.send(TelegramCommand::QrExpired { generation });
                    });
                    *qr_active = true;
                }
                Err(e) => {
                    let _ = event_tx.send(TelegramEvent::OperationError(e));
                    *qr_active = false;
                }
            }
            false
        }
        QrOutcome::PasswordPending => {
            *pending_password_token = fetch_password_token(client).await;
            let _ = event_tx.send(TelegramEvent::PasswordRequired);
            *qr_active = false;
            false
        }
        QrOutcome::Authorized => {
            let name = client
                .get_me()
                .await
                .map(|u| u.full_name().to_string())
                .unwrap_or_else(|_| "Telegram".to_string());
            let _ = event_tx.send(TelegramEvent::Connected {
                status_text: format!("Conectado como {name} · Cargando chats..."),
            });
            start_realtime_and_sync(
                client, stream_opt, peer_map, msg_cache, event_tx, cmd_tx, storage,
            )
            .await;
            persist_session(session, storage).await;
            *qr_active = false;
            true
        }
        QrOutcome::Failed(message) => {
            let _ = event_tx.send(TelegramEvent::OperationError(message));
            *qr_active = false;
            false
        }
    }
}

/// Clave del estado donde se guarda la sesión serializada de Telegram.
const TELEGRAM_SESSION_KEY: &str = "telegram.session";

/// Instantánea serializable de `SessionData`.
///
/// `SessionData` usa `HashMap` con claves `PeerId`, que no se pueden representar como
/// claves JSON, así que los pares se guardan como `Vec`.
#[derive(serde::Serialize, serde::Deserialize)]
struct SessionSnapshot {
    home_dc: i32,
    dc_options: Vec<DcOption>,
    peer_infos: Vec<(PeerId, PeerInfo)>,
    updates_state: UpdatesState,
}

/// Reconstruye una sesión en memoria desde el estado cifrado del almacén.
fn decode_snapshot(bytes: &[u8]) -> Option<MemorySession> {
    let snapshot: SessionSnapshot = serde_json::from_slice(bytes).ok()?;
    let mut data = SessionData {
        home_dc: snapshot.home_dc,
        updates_state: snapshot.updates_state,
        ..Default::default()
    };
    for option in snapshot.dc_options {
        data.dc_options.insert(option.id, option);
    }
    for (peer_id, info) in snapshot.peer_infos {
        data.peer_infos.insert(peer_id, info);
    }
    Some(MemorySession::from(data))
}

/// Captura la parte de la sesión necesaria para seguir autenticado tras reiniciar.
///
/// La caché de pares y las claves de centros de datos secundarios se regeneran solas;
/// la clave del DC principal y el estado de actualizaciones sí se conservan.
async fn snapshot_session(session: &MemorySession) -> Option<SessionSnapshot> {
    let home_dc = session.home_dc_id().ok()?;
    let mut dc_options = Vec::new();
    if let Ok(Some(option)) = session.dc_option(home_dc) {
        dc_options.push(option);
    }

    let mut peer_infos = Vec::new();
    let self_peer = PeerId::self_user();
    if let Ok(Some(info)) = session.peer(self_peer).await {
        peer_infos.push((self_peer, info));
    }

    let updates_state = session.updates_state().await.ok()?;
    Some(SessionSnapshot {
        home_dc,
        dc_options,
        peer_infos,
        updates_state,
    })
}

async fn load_session(storage: &Option<Arc<TokioMutex<Storage>>>) -> MemorySession {
    let Some(storage) = storage else {
        return MemorySession::default();
    };
    let bytes = {
        let storage = storage.lock().await;
        storage.get_state(TELEGRAM_SESSION_KEY).ok().flatten()
    };
    bytes
        .as_deref()
        .and_then(decode_snapshot)
        .unwrap_or_default()
}

async fn persist_session(
    session: Option<&Arc<MemorySession>>,
    storage: &Option<Arc<TokioMutex<Storage>>>,
) {
    let (Some(session), Some(storage)) = (session, storage) else {
        return;
    };
    let Some(snapshot) = snapshot_session(session).await else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(&snapshot) else {
        return;
    };
    let storage = storage.lock().await;
    let _ = storage.put_state(TELEGRAM_SESSION_KEY, &bytes);
}

/// Distingue un fallo definitivo de configuración de uno que merece reintento.
enum EnsureFailure {
    MissingCredentials,
    Transient,
}

/// Detiene el pool anterior y abre una sesión MTProto nueva.
///
/// Se usa tanto al conectar como al generar un QR "en frío" (por ejemplo, justo después
/// de cerrar sesión), para que `StartQrLogin` no dependa de un cliente ya creado.
async fn ensure_telegram_client(
    client_opt: &mut Option<Client>,
    creds_opt: &mut Option<TelegramApiCredentials>,
    stream_opt: &mut Option<TelegramUpdateStream>,
    session_opt: &mut Option<Arc<MemorySession>>,
    storage: &Option<Arc<TokioMutex<Storage>>>,
    pool_handle_opt: &mut Option<SenderPoolFatHandle>,
    event_tx: &std_mpsc::Sender<TelegramEvent>,
) -> Result<(), EnsureFailure> {
    if client_opt.is_some() && creds_opt.is_some() && stream_opt.is_some() && session_opt.is_some()
    {
        return Ok(());
    }

    if let Some(handle) = pool_handle_opt.take() {
        let _ = handle.quit();
    }
    *client_opt = None;
    *creds_opt = None;
    *stream_opt = None;
    *session_opt = None;

    let creds = match PersistedConfig::load().telegram_api_credentials() {
        Ok(creds) => creds,
        Err(e) => {
            let _ = event_tx.send(TelegramEvent::OperationError(e.to_string()));
            return Err(EnsureFailure::MissingCredentials);
        }
    };

    let session_arc = Arc::new(load_session(storage).await);
    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::new(Arc::clone(&session_arc), creds.api_id);
    tokio::spawn(runner.run());

    let client = Client::new(handle.clone());
    let stream = match client
        .stream_updates(updates, UpdatesConfiguration { catch_up: true })
        .await
    {
        Ok(stream) => stream,
        Err(e) => {
            let _ = handle.quit();
            let _ = event_tx.send(TelegramEvent::OperationError(format!(
                "No se pudo abrir el canal de actualizaciones: {e}"
            )));
            return Err(EnsureFailure::Transient);
        }
    };

    *pool_handle_opt = Some(handle);
    *client_opt = Some(client);
    *creds_opt = Some(creds);
    *stream_opt = Some(stream);
    *session_opt = Some(session_arc);
    Ok(())
}

/// Espera entre reintentos: 1, 2, 4, 8, 16 y como máximo 30 segundos.
fn reconnect_backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(5)).min(30))
}

/// Decide si un error de MTProto invalida definitivamente la sesión guardada.
///
/// Solo estos casos justifican borrar la cuenta recordada; timeouts, cortes de
/// red o errores de transporte se reintentan sin tocar el estado persistido.
fn is_session_lost(error: &InvocationError) -> bool {
    match error {
        InvocationError::Rpc(rpc) => {
            matches!(
                rpc.name.as_str(),
                "AUTH_KEY_UNREGISTERED"
                    | "AUTH_KEY_INVALID"
                    | "AUTH_KEY_DUPLICATED"
                    | "SESSION_REVOKED"
                    | "SESSION_EXPIRED"
                    | "USER_DEACTIVATED"
                    | "USER_DEACTIVATED_BAN"
            ) || (rpc.code == 401 && rpc.name.starts_with("AUTH_KEY"))
        }
        _ => false,
    }
}

pub(crate) async fn run_telegram_worker(
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<TelegramCommand>,
    cmd_tx: tokio_mpsc::UnboundedSender<TelegramCommand>,
    event_tx: std_mpsc::Sender<TelegramEvent>,
) {
    enum Next {
        Cmd(TelegramCommand),
        QrScanned,
        Ignored,
        Error(String),
    }

    let mut client_opt: Option<Client> = None;
    let mut creds_opt: Option<TelegramApiCredentials> = None;
    let mut stream_opt: Option<TelegramUpdateStream> = None;
    let mut session_opt: Option<Arc<MemorySession>> = None;
    let mut pool_handle_opt: Option<SenderPoolFatHandle> = None;
    let mut qr_active = false;
    let mut qr_generation = 0u64;
    // Reintentos de conexión independientes del QR. La generación invalida los
    // temporizadores viejos cuando el usuario cierra sesión o pide otra acción.
    let mut reconnect_attempt: u32 = 0;
    let mut reconnect_generation: u64 = 0;
    let mut pending_password_token: Option<PasswordToken> = None;
    let mut peer_map: HashMap<ChatId, PeerRef> = HashMap::new();
    let msg_cache: MessageCache = Arc::new(TokioMutex::new(HashMap::new()));
    let storage = match Storage::open("telegram") {
        Ok(storage) => Some(Arc::new(TokioMutex::new(storage))),
        Err(error) => {
            let _ = event_tx.send(TelegramEvent::OperationError(format!(
                "No se pudo abrir el almacén cifrado de Telegram: {error}"
            )));
            None
        }
    };

    loop {
        // Mientras se espera el escaneo hay que seguir atendiendo comandos y, a la vez,
        // las actualizaciones MTProto: `updateLoginToken` llega por ese canal.
        let next = match (qr_active, stream_opt.as_mut()) {
            (true, Some(stream)) => {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                        Some(cmd) => Next::Cmd(cmd),
                        None => break,
                    },
                    update = stream.next_raw() => match update {
                        Ok((tl::enums::Update::LoginToken, _, _)) => Next::QrScanned,
                        Ok(_) => Next::Ignored,
                        Err(e) => Next::Error(e.to_string()),
                    },
                }
            }
            _ => match cmd_rx.recv().await {
                Some(cmd) => Next::Cmd(cmd),
                None => break,
            },
        };

        match next {
            Next::Ignored => continue,
            Next::Error(e) => {
                let _ = event_tx.send(TelegramEvent::OperationError(format!(
                    "Error en el canal de actualizaciones de Telegram: {e}"
                )));
                let _ = cmd_tx.send(TelegramCommand::Reconnect);
                continue;
            }
            Next::QrScanned => {
                qr_active = false;
                if let (Some(client), Some(creds), Some(session)) = (
                    client_opt.as_ref(),
                    creds_opt.as_ref(),
                    session_opt.as_ref(),
                ) {
                    let _ = event_tx.send(TelegramEvent::QrScanned);
                    qr_generation += 1;
                    let outcome = export_qr_token(client, session, creds).await;
                    apply_qr_outcome(
                        outcome,
                        client,
                        &cmd_tx,
                        &event_tx,
                        session_opt.as_ref(),
                        &storage,
                        qr_generation,
                        &mut stream_opt,
                        &mut peer_map,
                        &msg_cache,
                        &mut pending_password_token,
                        &mut qr_active,
                    )
                    .await;
                }
                continue;
            }
            Next::Cmd(cmd) => match cmd {
                TelegramCommand::ConnectAndCheck => {
                    if let Err(failure) = ensure_telegram_client(
                        &mut client_opt,
                        &mut creds_opt,
                        &mut stream_opt,
                        &mut session_opt,
                        &storage,
                        &mut pool_handle_opt,
                        &event_tx,
                    )
                    .await
                    {
                        if matches!(failure, EnsureFailure::Transient) {
                            let _ = cmd_tx.send(TelegramCommand::Reconnect);
                        }
                        continue;
                    }
                    let (Some(client), Some(_creds)) = (client_opt.clone(), creds_opt.clone())
                    else {
                        continue;
                    };

                    match tokio::time::timeout(Duration::from_secs(12), client.is_authorized())
                        .await
                    {
                        Ok(Ok(true)) => {
                            reconnect_attempt = 0;
                            let _ = event_tx.send(TelegramEvent::Connected {
                                status_text: "Conectado a Telegram · Sincronizando chats..."
                                    .to_string(),
                            });
                            start_realtime_and_sync(
                                &client,
                                &mut stream_opt,
                                &mut peer_map,
                                &msg_cache,
                                &event_tx,
                                &cmd_tx,
                                &storage,
                            )
                            .await;
                            persist_session(session_opt.as_ref(), &storage).await;
                        }
                        Ok(Ok(false)) => {
                            // No hay clave guardada: es un cierre de sesión, no un
                            // progreso. Así el panel vuelve a ofrecer «Iniciar sesión».
                            let _ = event_tx.send(TelegramEvent::LoggedOut {
                                status_text:
                                    "Sin sesión guardada. Inicia sesión con QR desde Servicios."
                                        .to_string(),
                            });
                        }
                        Ok(Err(e)) => {
                            if is_session_lost(&e) {
                                // La clave fue revocada o la cuenta se desactivó: la
                                // sesión guardada ya no sirve y hay que volver a vincular.
                                reconnect_generation += 1;
                                reconnect_attempt = 0;
                                let _ = event_tx.send(TelegramEvent::SessionLost {
                                    status_text: format!(
                                        "La sesión de Telegram ya no es válida ({e}). Vuelve a iniciar sesión con QR."
                                    ),
                                });
                                if let Some(storage) = &storage {
                                    let _ = storage.lock().await.delete_state(TELEGRAM_SESSION_KEY);
                                }
                            } else {
                                let _ = event_tx.send(TelegramEvent::OperationError(format!(
                                    "No se pudo verificar la sesión de Telegram: {e}. Reintentando…"
                                )));
                                let _ = cmd_tx.send(TelegramCommand::Reconnect);
                            }
                        }
                        Err(_) => {
                            let _ = event_tx.send(TelegramEvent::OperationError(
                                "Tiempo de espera agotado al conectar con Telegram. Reintentando…"
                                    .to_string(),
                            ));
                            let _ = cmd_tx.send(TelegramCommand::Reconnect);
                        }
                    }
                }

                TelegramCommand::Reconnect => {
                    reconnect_generation += 1;
                    let generation = reconnect_generation;
                    // Suelta la conexión actual para que el próximo intento abra una
                    // sesión MTProto nueva; el archivo de sesión sigue intacto.
                    if let Some(handle) = pool_handle_opt.take() {
                        let _ = handle.quit();
                    }
                    client_opt = None;
                    creds_opt = None;
                    stream_opt = None;
                    session_opt = None;
                    qr_active = false;
                    let delay = reconnect_backoff(reconnect_attempt);
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    let _ = event_tx.send(TelegramEvent::Connecting {
                        status_text: format!(
                            "Sin conexión con Telegram. Reintentando en {} s…",
                            delay.as_secs()
                        ),
                    });
                    let tx = cmd_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = tx.send(TelegramCommand::RetryConnect { generation });
                    });
                }

                TelegramCommand::RetryConnect { generation } => {
                    if generation != reconnect_generation {
                        continue;
                    }
                    let _ = cmd_tx.send(TelegramCommand::ConnectAndCheck);
                }

                TelegramCommand::StartQrLogin => {
                    // Puede llegar "en frío" tras cerrar sesión: creamos cliente y stream
                    // si no existen, en vez de exigir una conexión previa.
                    if let Err(failure) = ensure_telegram_client(
                        &mut client_opt,
                        &mut creds_opt,
                        &mut stream_opt,
                        &mut session_opt,
                        &storage,
                        &mut pool_handle_opt,
                        &event_tx,
                    )
                    .await
                    {
                        if matches!(failure, EnsureFailure::Transient) {
                            let _ = cmd_tx.send(TelegramCommand::Reconnect);
                        }
                        continue;
                    }
                    let (Some(client), Some(creds), Some(session)) =
                        (client_opt.clone(), creds_opt.clone(), session_opt.clone())
                    else {
                        continue;
                    };

                    qr_active = false;
                    pending_password_token = None;
                    qr_generation += 1;
                    // Un QR explícito cancela cualquier reintento pendiente.
                    reconnect_generation += 1;
                    reconnect_attempt = 0;
                    let _ = event_tx.send(TelegramEvent::Connecting {
                        status_text: "Generando un código QR nuevo...".to_string(),
                    });
                    let outcome = export_qr_token(&client, session.as_ref(), &creds).await;
                    apply_qr_outcome(
                        outcome,
                        &client,
                        &cmd_tx,
                        &event_tx,
                        session_opt.as_ref(),
                        &storage,
                        qr_generation,
                        &mut stream_opt,
                        &mut peer_map,
                        &msg_cache,
                        &mut pending_password_token,
                        &mut qr_active,
                    )
                    .await;
                }

                TelegramCommand::QrExpired { generation } => {
                    if qr_active && generation == qr_generation {
                        if let Err(failure) = ensure_telegram_client(
                            &mut client_opt,
                            &mut creds_opt,
                            &mut stream_opt,
                            &mut session_opt,
                            &storage,
                            &mut pool_handle_opt,
                            &event_tx,
                        )
                        .await
                        {
                            qr_active = false;
                            if matches!(failure, EnsureFailure::Transient) {
                                let _ = cmd_tx.send(TelegramCommand::Reconnect);
                            }
                            continue;
                        }
                        let (Some(client), Some(creds), Some(session)) =
                            (client_opt.clone(), creds_opt.clone(), session_opt.clone())
                        else {
                            qr_active = false;
                            continue;
                        };

                        qr_active = false;
                        qr_generation += 1;
                        let _ = event_tx.send(TelegramEvent::Connecting {
                            status_text: "El código caducó. Generando uno nuevo...".to_string(),
                        });
                        let outcome = export_qr_token(&client, session.as_ref(), &creds).await;
                        apply_qr_outcome(
                            outcome,
                            &client,
                            &cmd_tx,
                            &event_tx,
                            session_opt.as_ref(),
                            &storage,
                            qr_generation,
                            &mut stream_opt,
                            &mut peer_map,
                            &msg_cache,
                            &mut pending_password_token,
                            &mut qr_active,
                        )
                        .await;
                    }
                }

                TelegramCommand::CancelQrLogin => {
                    qr_active = false;
                    qr_generation += 1;
                    let _ = event_tx.send(TelegramEvent::QrCancelled);
                    let _ = event_tx.send(TelegramEvent::LoginCancelled {
                        status_text: "Acceso por QR cancelado.".to_string(),
                    });
                }

                TelegramCommand::SubmitPassword { password } => {
                    let Some(client) = client_opt.as_ref() else {
                        continue;
                    };
                    let token = match pending_password_token.take() {
                        Some(token) => token,
                        None => match fetch_password_token(client).await {
                            Some(token) => token,
                            None => {
                                let _ = event_tx.send(TelegramEvent::OperationError(
                                    "No se pudo consultar la política de contraseñas de Telegram."
                                        .to_string(),
                                ));
                                continue;
                            }
                        },
                    };
                    let _ = event_tx.send(TelegramEvent::Connecting {
                        status_text: "Verificando contraseña 2FA...".to_string(),
                    });
                    match tokio::time::timeout(
                        Duration::from_secs(25),
                        client.check_password(token, password.trim().as_bytes()),
                    )
                    .await
                    {
                        Ok(Ok(user)) => {
                            pending_password_token = None;
                            let name = user.full_name().to_string();
                            reconnect_attempt = 0;
                            let _ = event_tx.send(TelegramEvent::Connected {
                                status_text: format!("Conectado como {name} · Cargando chats..."),
                            });
                            start_realtime_and_sync(
                                client,
                                &mut stream_opt,
                                &mut peer_map,
                                &msg_cache,
                                &event_tx,
                                &cmd_tx,
                                &storage,
                            )
                            .await;
                            persist_session(session_opt.as_ref(), &storage).await;
                        }
                        Ok(Err(SignInError::InvalidPassword(token))) => {
                            pending_password_token = Some(token);
                            let _ = event_tx.send(TelegramEvent::OperationError(
                            "Contraseña 2FA incorrecta. Comprueba lo escrito e inténtalo de nuevo."
                                .to_string(),
                        ));
                        }
                        Ok(Err(e)) => {
                            let _ = event_tx.send(TelegramEvent::OperationError(format!(
                                "Error verificando la contraseña 2FA: {e}"
                            )));
                        }
                        Err(_) => {
                            let _ = event_tx.send(TelegramEvent::OperationError(
                            "Tiempo agotado verificando 2FA. Prueba con la compilación release, el cifrado es más rápido.".to_string(),
                        ));
                        }
                    }
                }

                TelegramCommand::LoadHistory {
                    chat_id,
                    read_inbox_max_id,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_hist = client.clone();
                        let tx_hist = event_tx.clone();
                        let cache_hist = Arc::clone(&msg_cache);
                        let storage_hist = storage.clone();
                        tokio::spawn(async move {
                            let mut msg_iter = client_hist.iter_messages(peer_ref);
                            let mut history = Vec::new();
                            let mut media_to_dl = Vec::new();
                            let mut count = 0usize;
                            let mut past_read_boundary_count = 0usize;

                            while count < 55 {
                                match tokio::time::timeout(Duration::from_secs(10), msg_iter.next())
                                    .await
                                {
                                    Ok(Ok(Some(msg))) => {
                                        let msg_id = msg.id();
                                        cache_hist
                                            .lock()
                                            .await
                                            .insert((chat_id.clone(), msg_id), msg.clone());

                                        let (_, _, dl_kind) = describe_message_text_and_media(&msg);
                                        let media_kind = media_kind_from_downloadable(dl_kind);
                                        let ext = media_extension(dl_kind);
                                        let cached_media = PersistedConfig::media_dir()
                                            .join(format!("{}_{}.{}", chat_id, msg_id, ext));
                                        // Un archivo vacío o una imagen sin cabecera
                                        // cuenta como ausencia de caché y se elimina
                                        // antes de reintentar la descarga.
                                        let cached_ok = cached_media_is_valid(
                                            &cached_media,
                                            media_is_image(media_kind),
                                        );
                                        let mut queued = false;
                                        let existing_media = if cached_ok {
                                            Some(cached_media)
                                        } else {
                                            if media_metadata(&msg).ttl_seconds.is_none()
                                                && should_auto_download(
                                                    dl_kind,
                                                    downloadable_size(&msg),
                                                )
                                                && let Some(media) = msg.media()
                                            {
                                                queued = true;
                                                media_to_dl.push((
                                                    msg_id,
                                                    media,
                                                    cached_media,
                                                    media_kind,
                                                ));
                                            }
                                            None
                                        };

                                        let (mut mock_msg, _) = build_mock_message_from_tg(
                                            &msg,
                                            "Contacto",
                                            existing_media,
                                        );
                                        if queued {
                                            mock_msg.media_state = MediaDownloadState::Queued;
                                        }
                                        history.push(mock_msg);
                                        count += 1;

                                        if read_inbox_max_id > 0
                                            && (msg_id as i64) <= read_inbox_max_id
                                        {
                                            past_read_boundary_count += 1;
                                            if count >= 30 && past_read_boundary_count >= 5 {
                                                break;
                                            }
                                        } else if read_inbox_max_id <= 0 && count >= 30 {
                                            break;
                                        }
                                    }
                                    _ => break,
                                }
                            }

                            history.reverse();
                            // Fusionar tombstones locales: un efímero ya consumido no
                            // debe reaparecer con su multimedia al recargar el chat.
                            if let Some(storage) = &storage_hist {
                                let storage = storage.lock().await;
                                let consumed = storage
                                    .load_consumed_message_ids(&chat_id)
                                    .unwrap_or_default();
                                for message in &mut history {
                                    if consumed.contains(&message.id) {
                                        message.ephemeral_consumed = true;
                                        message.image_path = None;
                                    }
                                }
                                for message in &history {
                                    let _ = storage.upsert_message(&chat_id, message);
                                }
                            }
                            // Rellenar vista previa de respuestas (`reply_to_preview`) si el mensaje citado está en el historial
                            let preview_lookup: HashMap<MessageId, String> = history
                                .iter()
                                .map(|m| {
                                    (
                                        m.id.clone(),
                                        format!(
                                            "{}: {}",
                                            m.sender,
                                            single_line_preview(&m.preview_text)
                                        ),
                                    )
                                })
                                .collect();
                            for m in &mut history {
                                if let Some(rid) = m.reply_to_id.clone() {
                                    m.reply_to_preview = preview_lookup
                                        .get(&rid)
                                        .cloned()
                                        .or_else(|| Some(format!("Mensaje #{}", rid)));
                                }
                            }

                            if !history.is_empty() {
                                let _ = tx_hist.send(TelegramEvent::HistoryLoaded {
                                    chat_id: chat_id.clone(),
                                    messages: history,
                                });
                            }

                            let pins = fetch_pinned_messages(
                                &client_hist,
                                &peer_ref,
                                &chat_id,
                                &cache_hist,
                            )
                            .await;
                            let (pinned_id, pinned_preview) = pins
                                .first()
                                .map(|(id, preview)| (Some(*id), Some(preview.clone())))
                                .unwrap_or((None, None));
                            let pinned = pinned_id.map(MessageId::from);
                            let _ = tx_hist.send(TelegramEvent::PinnedMessageSynced {
                                chat_id: chat_id.clone(),
                                msg_id: pinned,
                                preview: pinned_preview,
                            });
                            let _ = tx_hist.send(TelegramEvent::PinnedMessagesSynced {
                                chat_id: chat_id.clone(),
                                pins: pins
                                    .iter()
                                    .map(|(id, preview)| (MessageId::from(*id), preview.clone()))
                                    .collect(),
                            });

                            let _ = client_hist.mark_as_read(peer_ref).await;

                            // Cola acotada por concurrencia real: se procesan TODOS los
                            // medios elegibles, no solo los primeros 24, pero nunca hay
                            // más de `DOWNLOAD_CONCURRENCY` descargas en vuelo.
                            let mut downloads = media_to_dl.into_iter();
                            let mut in_flight = tokio::task::JoinSet::new();
                            loop {
                                while in_flight.len() < DOWNLOAD_CONCURRENCY {
                                    let Some((msg_id, media, path, kind)) = downloads.next() else {
                                        break;
                                    };
                                    in_flight.spawn(download_and_publish(
                                        client_hist.clone(),
                                        media,
                                        chat_id.clone(),
                                        msg_id,
                                        path,
                                        kind,
                                        Duration::from_secs(45),
                                        tx_hist.clone(),
                                        storage_hist.clone(),
                                    ));
                                }
                                if in_flight.is_empty() {
                                    break;
                                }
                                let _ = in_flight.join_next().await;
                            }
                            let dir = PersistedConfig::media_dir();
                            let _ = tokio::task::spawn_blocking(move || {
                                prune_media_cache(&dir, MEDIA_CACHE_LIMIT_BYTES)
                            })
                            .await;
                        });
                    }
                }

                TelegramCommand::MarkAsRead { chat_id } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_read = client.clone();
                        tokio::spawn(async move {
                            let _ = client_read.mark_as_read(peer_ref).await;
                        });
                    }
                }

                TelegramCommand::MarkAsUnread { chat_id } => {
                    // `messages.markDialogUnread` sí existe en la capa actual: se aplica en el
                    // servidor y se confirma a la UI para que los syncs no lo reviertan.
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_unread = client.clone();
                        let tx_unread = event_tx.clone();
                        tokio::spawn(async move {
                            let req = tl::functions::messages::MarkDialogUnread {
                                unread: true,
                                parent_peer: None,
                                peer: dialog_peer(&peer_ref),
                            };
                            match client_unread.invoke(&req).await {
                                Ok(_) => {
                                    let _ = tx_unread.send(TelegramEvent::UnreadMarked { chat_id });
                                }
                                Err(error) => {
                                    let _ = tx_unread.send(TelegramEvent::OperationError(format!(
                                        "No se pudo marcar el chat como no leído: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::SendMessage {
                    chat_id,
                    text,
                    reply_to_msg_id,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_send = client.clone();
                        let tx_send = event_tx.clone();
                        let cache_send = Arc::clone(&msg_cache);
                        tokio::spawn(async move {
                            let _ = client_send.mark_as_read(peer_ref).await;
                            let send_res = if let Some(rid) = reply_to_msg_id {
                                let orig_opt = cache_send
                                    .lock()
                                    .await
                                    .get(&(chat_id.clone(), rid.as_i64() as i32))
                                    .cloned();
                                if let Some(orig_msg) = orig_opt {
                                    orig_msg.reply(text.as_str()).await
                                } else {
                                    client_send.send_message(peer_ref, text.as_str()).await
                                }
                            } else {
                                client_send.send_message(peer_ref, text.as_str()).await
                            };

                            match send_res {
                                Ok(sent_msg) => {
                                    let msg_id = sent_msg.id();
                                    cache_send
                                        .lock()
                                        .await
                                        .insert((chat_id.clone(), msg_id), sent_msg.clone());
                                    let (mock_msg, _) =
                                        build_mock_message_from_tg(&sent_msg, "Tú", None);
                                    let _ = tx_send.send(TelegramEvent::IncomingMessage {
                                        chat_id,
                                        contact_name: "Tú".to_string(),
                                        message: mock_msg,
                                    });
                                }
                                Err(e) => {
                                    let _ = tx_send.send(TelegramEvent::OperationError(format!(
                                        "No se pudo enviar el mensaje por Telegram: {}",
                                        e
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::SendAttachment {
                    chat_id,
                    path,
                    caption,
                    reply_to_msg_id,
                    as_file,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_send = client.clone();
                        let tx_send = event_tx.clone();
                        let cache_send = Arc::clone(&msg_cache);
                        tokio::spawn(async move {
                            let uploaded = match client_send.upload_file(&path).await {
                                Ok(uploaded) => uploaded,
                                Err(error) => {
                                    let _ = tx_send.send(TelegramEvent::OperationError(format!(
                                        "No se pudo subir el archivo a Telegram: {error}"
                                    )));
                                    return;
                                }
                            };

                            let kind = media_kind_from_path(&path);
                            let is_photo = !as_file && kind == MediaKind::Photo;
                            let mut media = InputMedia::new().caption(caption);
                            media = if is_photo {
                                media.photo(uploaded)
                            } else if !as_file && kind == MediaKind::Video {
                                media.media(
                                    InputVideo::new(uploaded)
                                        .mime_type(mime_for_path(&path))
                                        .supports_streaming(true),
                                )
                            } else if !as_file
                                && matches!(kind, MediaKind::Audio | MediaKind::Voice)
                            {
                                media.media(
                                    InputAudio::new(uploaded)
                                        .mime_type(mime_for_path(&path))
                                        .voice(kind == MediaKind::Voice),
                                )
                            } else {
                                media.document(uploaded)
                            };
                            if let Some(reply_id) = reply_to_msg_id {
                                media = media.reply_to(Some(reply_id.as_i64() as i32));
                            }

                            match client_send.send_album(peer_ref, vec![media]).await {
                                Ok(messages) => {
                                    if let Some(Some(sent_msg)) = messages.into_iter().next() {
                                        let msg_id = sent_msg.id();
                                        cache_send
                                            .lock()
                                            .await
                                            .insert((chat_id.clone(), msg_id), sent_msg.clone());
                                        let (mock_msg, _) =
                                            build_mock_message_from_tg(&sent_msg, "Tú", Some(path));
                                        let _ = tx_send.send(TelegramEvent::IncomingMessage {
                                            chat_id,
                                            contact_name: "Tú".to_string(),
                                            message: mock_msg,
                                        });
                                    }
                                }
                                Err(error) => {
                                    let _ = tx_send.send(TelegramEvent::OperationError(format!(
                                        "No se pudo enviar el archivo por Telegram: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::EditMessage {
                    chat_id,
                    msg_id,
                    new_text,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_edit = client.clone();
                        let cache_edit = Arc::clone(&msg_cache);
                        tokio::spawn(async move {
                            let wire_id = msg_id.as_i64() as i32;
                            let cached_opt = cache_edit
                                .lock()
                                .await
                                .get(&(chat_id.clone(), wire_id))
                                .cloned();
                            if let Some(msg) = cached_opt {
                                let _ = msg.edit(new_text.as_str()).await;
                            } else {
                                let mut iter = client_edit.iter_messages(peer_ref);
                                let mut scanned = 0usize;
                                while scanned < 80 {
                                    match tokio::time::timeout(Duration::from_secs(8), iter.next())
                                        .await
                                    {
                                        Ok(Ok(Some(m))) => {
                                            scanned += 1;
                                            if m.id() == wire_id {
                                                let _ = m.edit(new_text.as_str()).await;
                                                cache_edit
                                                    .lock()
                                                    .await
                                                    .insert((chat_id.clone(), wire_id), m);
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                            }
                        });
                    }
                }

                TelegramCommand::DeleteMessage { chat_id, msg_id } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_del = client.clone();
                        let cache_del = Arc::clone(&msg_cache);
                        let tx_del = event_tx.clone();
                        tokio::spawn(async move {
                            let wire_id = msg_id.as_i64() as i32;
                            let cached_opt =
                                cache_del.lock().await.remove(&(chat_id.clone(), wire_id));
                            let result = if let Some(msg) = cached_opt {
                                msg.delete().await.map(|_| ())
                            } else {
                                client_del
                                    .delete_messages(peer_ref, &[wire_id])
                                    .await
                                    .map(|_| ())
                            };
                            if let Err(error) = result {
                                let _ = tx_del.send(TelegramEvent::OperationError(format!(
                                    "No se pudo eliminar el mensaje: {error}"
                                )));
                            }
                        });
                    }
                }

                TelegramCommand::SendReaction {
                    chat_id,
                    msg_id,
                    emoji,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                        && !msg_id.is_zero()
                    {
                        let client_react = client.clone();
                        let tx_react = event_tx.clone();
                        tokio::spawn(async move {
                            let wire_id = msg_id.as_i64() as i32;
                            let reaction_field = emoji.map(|em| {
                                vec![tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                                    emoticon: em,
                                })]
                            });
                            let req = tl::functions::messages::SendReaction {
                                big: false,
                                add_to_recent: true,
                                peer: peer_ref.into(),
                                msg_id: wire_id,
                                reaction: reaction_field,
                            };
                            if let Err(error) = client_react.invoke(&req).await {
                                let _ = tx_react.send(TelegramEvent::OperationError(format!(
                                    "No se pudo enviar la reacción: {error}"
                                )));
                            }
                        });
                    }
                }

                TelegramCommand::PinChat { chat_id, pinned } => {
                    if let Some(storage) = &storage {
                        let _ = storage.lock().await.set_pinned(&chat_id, pinned);
                    }
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_pin = client.clone();
                        let tx_pin = event_tx.clone();
                        tokio::spawn(async move {
                            let req = tl::functions::messages::ToggleDialogPin {
                                pinned,
                                peer: dialog_peer(&peer_ref),
                            };
                            match client_pin.invoke(&req).await {
                                Ok(_) => {
                                    let _ =
                                        tx_pin.send(TelegramEvent::ChatPinned { chat_id, pinned });
                                }
                                Err(error) => {
                                    let _ = tx_pin.send(TelegramEvent::OperationError(format!(
                                        "No se pudo fijar el chat en Telegram: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::SetPinnedMessage { chat_id, msg_id } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_pin = client.clone();
                        let tx_pin = event_tx.clone();
                        tokio::spawn(async move {
                            let req = tl::functions::messages::UpdatePinnedMessage {
                                silent: false,
                                unpin: msg_id.is_none(),
                                pm_oneside: false,
                                peer: peer_ref.into(),
                                id: msg_id.as_ref().map(|id| id.as_i64() as i32).unwrap_or(0),
                            };
                            match client_pin.invoke(&req).await {
                                Ok(_) => {
                                    let _ = tx_pin.send(TelegramEvent::PinnedMessageSynced {
                                        chat_id,
                                        msg_id,
                                        preview: None,
                                    });
                                }
                                Err(error) => {
                                    let _ = tx_pin.send(TelegramEvent::OperationError(format!(
                                        "No se pudo fijar el mensaje: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::SetMuted { chat_id, muted } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_mute = client.clone();
                        let tx_mute = event_tx.clone();
                        tokio::spawn(async move {
                            let settings = tl::types::InputPeerNotifySettings {
                                show_previews: Some(true),
                                silent: Some(muted),
                                mute_until: muted.then_some(i32::MAX / 2),
                                sound: None,
                                stories_muted: None,
                                stories_hide_sender: None,
                                stories_sound: None,
                            };
                            let req = tl::functions::account::UpdateNotifySettings {
                                peer: tl::enums::InputNotifyPeer::Peer(
                                    tl::types::InputNotifyPeer {
                                        peer: peer_ref.into(),
                                    },
                                ),
                                settings: settings.into(),
                            };
                            match client_mute.invoke(&req).await {
                                Ok(_) => {
                                    let _ =
                                        tx_mute.send(TelegramEvent::ChatMuted { chat_id, muted });
                                }
                                Err(error) => {
                                    let _ = tx_mute.send(TelegramEvent::OperationError(format!(
                                        "No se pudo cambiar el silenciado del chat: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::DownloadMessageMedia { chat_id, msg_id } => {
                    if let Some(client) = client_opt.as_ref() {
                        let wire_id = msg_id.as_i64() as i32;
                        let mut cached = msg_cache
                            .lock()
                            .await
                            .get(&(chat_id.clone(), wire_id))
                            .cloned();
                        // Si el mensaje salió de `msg_cache` (cambio de chat, purga o
                        // reinicio) se recupera por ID en vez de salir en silencio.
                        if cached.is_none()
                            && let Some(&peer_ref) = peer_map.get(&chat_id)
                        {
                            cached = client
                                .get_messages_by_id(peer_ref, &[wire_id])
                                .await
                                .ok()
                                .and_then(|mut messages| messages.pop().flatten());
                        }
                        let Some(msg) = cached else {
                            let _ = event_tx.send(TelegramEvent::MessageMediaDownloadFailed {
                                chat_id,
                                msg_id,
                                reason: "El mensaje ya no está disponible. Vuelve a abrir la conversación.".to_string(),
                            });
                            continue;
                        };
                        let Some(media) = msg.media() else {
                            let _ = event_tx.send(TelegramEvent::MessageMediaDownloadFailed {
                                chat_id,
                                msg_id,
                                reason: "Este mensaje no tiene multimedia descargable.".to_string(),
                            });
                            continue;
                        };
                        let (_, _, dl_kind) = describe_message_text_and_media(&msg);
                        let ext = media_extension(dl_kind);
                        let kind = media_kind_from_downloadable(dl_kind);
                        let path = PersistedConfig::media_dir()
                            .join(format!("{}_{}.{}", chat_id, wire_id, ext));
                        let tx_dl = event_tx.clone();
                        let storage_dl = storage.clone();
                        let client_dl = client.clone();
                        tokio::spawn(async move {
                            download_and_publish(
                                client_dl,
                                media,
                                chat_id,
                                wire_id,
                                path,
                                kind,
                                Duration::from_secs(300),
                                tx_dl,
                                storage_dl,
                            )
                            .await;
                            let dir = PersistedConfig::media_dir();
                            let _ = tokio::task::spawn_blocking(move || {
                                prune_media_cache(&dir, MEDIA_CACHE_LIMIT_BYTES)
                            })
                            .await;
                        });
                    } else {
                        let _ = event_tx.send(TelegramEvent::MessageMediaDownloadFailed {
                            chat_id,
                            msg_id,
                            reason: "Telegram no está conectado. Se reintentará al reconectar."
                                .to_string(),
                        });
                    }
                }

                TelegramCommand::LoadMessageContext { chat_id, msg_id } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_ctx = client.clone();
                        let tx_ctx = event_tx.clone();
                        let cache_ctx = Arc::clone(&msg_cache);
                        let chat_ctx = chat_id.clone();
                        let target = msg_id.as_i64() as i32;
                        tokio::spawn(async move {
                            load_message_context(
                                &client_ctx,
                                peer_ref,
                                chat_ctx,
                                target,
                                &cache_ctx,
                                &tx_ctx,
                            )
                            .await;
                        });
                    } else {
                        let _ = event_tx.send(TelegramEvent::MessageNavigationFailed {
                            chat_id,
                            msg_id,
                            reason: "Telegram no está conectado.".to_string(),
                        });
                    }
                }

                TelegramCommand::SearchMessages {
                    chat_id,
                    query,
                    generation,
                } => {
                    let needle = query.trim().to_string();
                    if needle.is_empty() {
                        continue;
                    }
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_search = client.clone();
                        let tx_search = event_tx.clone();
                        let cache_search = Arc::clone(&msg_cache);
                        tokio::spawn(async move {
                            search_messages_remote(
                                &client_search,
                                peer_ref,
                                chat_id,
                                needle,
                                generation,
                                &cache_search,
                                &tx_search,
                            )
                            .await;
                        });
                    } else {
                        let _ = event_tx.send(TelegramEvent::MessageSearchFailed {
                            chat_id,
                            query: needle,
                            generation,
                            reason: "Telegram no está conectado.".to_string(),
                        });
                    }
                }

                TelegramCommand::ForwardMessage {
                    from_chat_id,
                    msg_id,
                    to_chat_id,
                } => {
                    if let (Some(client), Some(&from_peer), Some(&to_peer)) = (
                        client_opt.as_ref(),
                        peer_map.get(&from_chat_id),
                        peer_map.get(&to_chat_id),
                    ) {
                        let client_fwd = client.clone();
                        let tx_fwd = event_tx.clone();
                        tokio::spawn(async move {
                            let wire_id = msg_id.as_i64() as i32;
                            let req = tl::functions::messages::ForwardMessages {
                                silent: false,
                                background: false,
                                with_my_score: false,
                                drop_author: false,
                                drop_media_captions: false,
                                noforwards: false,
                                allow_paid_floodskip: false,
                                from_ephemeral: false,
                                from_peer: from_peer.into(),
                                id: vec![wire_id],
                                random_id: vec![rand_id()],
                                to_peer: to_peer.into(),
                                top_msg_id: None,
                                reply_to: None,
                                schedule_date: None,
                                schedule_repeat_period: None,
                                send_as: None,
                                quick_reply_shortcut: None,
                                effect: None,
                                video_timestamp: None,
                                allow_paid_stars: None,
                                suggested_post: None,
                            };
                            match client_fwd.invoke(&req).await {
                                Ok(tl::enums::Updates::UpdateShortSentMessage(sent)) => {
                                    let _ = tx_fwd.send(TelegramEvent::IncomingMessage {
                                        chat_id: to_chat_id,
                                        contact_name: "Tú".to_string(),
                                        message: MockMessage {
                                            id: MessageId::from(sent.id),
                                            author_id: None,
                                            sender: "Tú".to_string(),
                                            text: String::new(),
                                            markup_text: String::new(),
                                            preview_text: "↪ Mensaje reenviado".to_string(),
                                            time: format_tg_timestamp(&now_iso()),
                                            outgoing: true,
                                            edited: false,
                                            reply_to_id: None,
                                            reply_to_preview: None,
                                            image_path: None,
                                            media_kind: MediaKind::None,
                                            media_state:
                                                crate::model::MediaDownloadState::NotStarted,
                                            is_sticker: false,
                                            grouped_id: None,
                                            views: None,
                                            reactions: Vec::new(),
                                            my_reaction: None,
                                            ttl_seconds: None,
                                            media_size: None,
                                            media_name: None,
                                            ephemeral_consumed: false,
                                        },
                                    });
                                }
                                Ok(_) => {
                                    // Los updates del canal de Telegram entregarán el mensaje
                                    // reenviado con su contenido real en el chat destino.
                                }
                                Err(error) => {
                                    let _ = tx_fwd.send(TelegramEvent::OperationError(format!(
                                        "No se pudo reenviar el mensaje: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::ConsumeEphemeral { chat_id, msg_id } => {
                    // Operación oficial de Telegram: sin ella, el emisor seguiría
                    // viendo la multimedia como no consumida y podría reenviarla.
                    let numeric_id = msg_id.as_i64();
                    if numeric_id > 0
                        && let (Some(client), Some(peer_ref)) =
                            (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        use grammers_client::session::types::PeerKind;
                        let client_rpc = client.clone();
                        let peer_rpc = *peer_ref;
                        let tx_err = event_tx.clone();
                        let chat_id_evt = chat_id.clone();
                        let msg_id_evt = msg_id.clone();
                        tokio::spawn(async move {
                            let id = numeric_id as i32;
                            let result = match peer_rpc.id.kind() {
                                PeerKind::Channel => {
                                    let channel: tl::enums::InputChannel = (&peer_rpc).into();
                                    client_rpc
                                        .invoke(&tl::functions::channels::ReadMessageContents {
                                            channel,
                                            id: vec![id],
                                        })
                                        .await
                                        .map(|_| ())
                                }
                                _ => client_rpc
                                    .invoke(&tl::functions::messages::ReadMessageContents {
                                        id: vec![id],
                                    })
                                    .await
                                    .map(|_| ()),
                            };
                            if let Err(error) = result {
                                let _ = tx_err.send(TelegramEvent::OperationError(format!(
                                    "No se pudo confirmar el consumo de la multimedia: {error}"
                                )));
                            } else {
                                let _ = tx_err.send(TelegramEvent::EphemeralConsumed {
                                    chat_id: chat_id_evt.clone(),
                                    msg_id: msg_id_evt.clone(),
                                });
                            }
                        });
                    }
                    for ext in ["jpg", "webp", "mp4", "m4a", "ogg", "bin"] {
                        remove_cached_file(
                            &PersistedConfig::media_dir()
                                .join(format!("{}_{}.{}", chat_id, msg_id, ext)),
                        );
                    }
                    if let Some(storage) = &storage {
                        let _ = storage
                            .lock()
                            .await
                            .mark_ephemeral_consumed(&chat_id, &msg_id);
                    }
                }

                TelegramCommand::EnsureAvatar { chat_id } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        spawn_avatar_download(
                            client.clone(),
                            peer_ref,
                            chat_id.clone(),
                            event_tx.clone(),
                            AvatarPriority::High,
                        );
                    }
                }

                TelegramCommand::RegisterPeer { chat_id, peer_ref } => {
                    peer_map.insert(chat_id.clone(), peer_ref);
                    if let Some(client) = client_opt.as_ref() {
                        spawn_avatar_download(
                            client.clone(),
                            peer_ref,
                            chat_id,
                            event_tx.clone(),
                            AvatarPriority::High,
                        );
                    }
                }

                TelegramCommand::ArchiveChat { chat_id, archived } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_arch = client.clone();
                        let tx_arch = event_tx.clone();
                        tokio::spawn(async move {
                            let req = tl::functions::folders::EditPeerFolders {
                                folder_peers: vec![
                                    tl::types::InputFolderPeer {
                                        peer: peer_ref.into(),
                                        folder_id: if archived { 1 } else { 0 },
                                    }
                                    .into(),
                                ],
                            };
                            match client_arch.invoke(&req).await {
                                Ok(_) => {
                                    let _ = tx_arch
                                        .send(TelegramEvent::ChatArchived { chat_id, archived });
                                }
                                Err(error) => {
                                    let _ = tx_arch.send(TelegramEvent::OperationError(format!(
                                        "No se pudo archivar el chat: {error}"
                                    )));
                                }
                            }
                        });
                    }
                }

                TelegramCommand::ClearOrDeleteChat {
                    chat_id,
                    just_clear,
                } => {
                    if let (Some(client), Some(&peer_ref)) =
                        (client_opt.as_ref(), peer_map.get(&chat_id))
                    {
                        let client_del = client.clone();
                        let cache_del = Arc::clone(&msg_cache);
                        let tx_del = event_tx.clone();
                        let chat_id_del = chat_id.clone();
                        tokio::spawn(async move {
                            if just_clear {
                                use grammers_client::session::types::PeerKind;
                                // `deleteHistory` borra el historial completo; antes
                                // solo se borraban los 100 mensajes más recientes.
                                let result = match peer_ref.id.kind() {
                                    PeerKind::Channel => {
                                        let channel: tl::enums::InputChannel = peer_ref.into();
                                        client_del
                                            .invoke(&tl::functions::channels::DeleteHistory {
                                                for_everyone: false,
                                                channel,
                                                max_id: 0,
                                            })
                                            .await
                                            .map(|_| ())
                                    }
                                    _ => {
                                        let peer: tl::enums::InputPeer = peer_ref.into();
                                        client_del
                                            .invoke(&tl::functions::messages::DeleteHistory {
                                                just_clear: true,
                                                revoke: true,
                                                peer,
                                                max_id: 0,
                                                min_date: None,
                                                max_date: None,
                                            })
                                            .await
                                            .map(|_| ())
                                    }
                                };
                                match result {
                                    Ok(()) => {
                                        cache_del
                                            .lock()
                                            .await
                                            .retain(|(cid, _), _| cid != &chat_id_del);
                                        let _ = tx_del.send(TelegramEvent::HistoryCleared {
                                            chat_id: chat_id_del,
                                        });
                                    }
                                    Err(error) => {
                                        let _ = tx_del.send(TelegramEvent::OperationError(
                                            format!("No se pudo vaciar el historial: {error}"),
                                        ));
                                    }
                                }
                            } else {
                                let result = client_del.delete_dialog(peer_ref).await;
                                match result {
                                    Ok(_) => {
                                        cache_del
                                            .lock()
                                            .await
                                            .retain(|(cid, _), _| cid != &chat_id);
                                        let _ = tx_del.send(TelegramEvent::ChatDeleted {
                                            chat_id: chat_id_del,
                                        });
                                    }
                                    Err(error) => {
                                        let _ = tx_del.send(TelegramEvent::OperationError(
                                            format!("No se pudo eliminar el chat: {error}"),
                                        ));
                                    }
                                }
                            }
                        });
                    }
                }

                TelegramCommand::Logout { restart_qr } => {
                    // Las tareas en tiempo real pueden conservar clones del cliente:
                    // hay que pedirle al pool que pare antes de abrir otra sesión.
                    if let Some(handle) = pool_handle_opt.take() {
                        let _ = handle.quit();
                    }
                    client_opt = None;
                    creds_opt = None;
                    stream_opt = None;
                    session_opt = None;
                    qr_active = false;
                    qr_generation += 1;
                    pending_password_token = None;
                    peer_map.clear();
                    msg_cache.lock().await.clear();
                    if let Some(storage) = &storage {
                        let _ = storage.lock().await.delete_state(TELEGRAM_SESSION_KEY);
                    }
                    for path in PersistedConfig::legacy_telegram_session_paths() {
                        let _ = fs::remove_file(path);
                    }
                    let status_text = if restart_qr {
                        "Sesión cerrada. Generando un código QR nuevo..."
                    } else {
                        "Sesión cerrada. Volviendo al Inicio."
                    };
                    reconnect_attempt = 0;
                    reconnect_generation += 1;
                    let _ = event_tx.send(TelegramEvent::LoggedOut {
                        status_text: status_text.to_string(),
                    });
                    if restart_qr {
                        // Reconexión en frío: el propio worker crea cliente y QR.
                        let _ = cmd_tx.send(TelegramCommand::StartQrLogin);
                    }
                }
            },
        }
    }
}

/// Implementación del motor de Telegram del `trait Backend`.
#[derive(Clone, Copy, Default)]
pub(crate) struct TelegramBackend;

impl Backend for TelegramBackend {
    type Command = TelegramCommand;
    type Event = TelegramEvent;

    fn descriptor(&self) -> &'static BackendDescriptor {
        crate::backends::descriptor(BackendKind::Telegram)
    }

    fn spawn(
        &self,
        event_tx: std_mpsc::Sender<Self::Event>,
    ) -> tokio_mpsc::UnboundedSender<Self::Command> {
        spawn_telegram_runtime(event_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MemorySession, QrOutcome, Session, SessionData, decode_snapshot, import_error_outcome,
        is_session_lost, reconnect_backoff, snapshot_session,
    };
    use grammers_client::InvocationError;
    use grammers_client::sender::RpcError;

    fn rpc(code: i32, name: &str) -> InvocationError {
        InvocationError::Rpc(RpcError {
            code,
            name: name.to_string(),
            value: None,
            caused_by: None,
        })
    }

    #[tokio::test]
    async fn la_sesion_se_serializa_y_restaura_con_su_clave() {
        let mut data = SessionData {
            home_dc: 2,
            ..Default::default()
        };
        let mut option = data
            .dc_options
            .get(&2)
            .cloned()
            .expect("el DC 2 es conocido por defecto");
        option.auth_key = Some([7u8; 256]);
        data.dc_options.insert(2, option);
        data.updates_state = grammers_client::session::types::UpdatesState {
            pts: 123,
            ..Default::default()
        };
        let session = MemorySession::from(data);

        let snapshot = snapshot_session(&session).await.expect("debe capturarse");
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let restored = decode_snapshot(&bytes).expect("debe restaurarse");

        assert_eq!(restored.home_dc_id().unwrap(), 2);
        assert_eq!(
            restored.dc_option(2).unwrap().unwrap().auth_key,
            Some([7u8; 256])
        );
        assert_eq!(restored.updates_state().await.unwrap().pts, 123);
    }

    #[test]
    fn solo_los_errores_de_clave_revocada_pierden_la_sesion() {
        assert!(is_session_lost(&rpc(401, "AUTH_KEY_UNREGISTERED")));
        assert!(is_session_lost(&rpc(401, "SESSION_REVOKED")));
        assert!(is_session_lost(&rpc(401, "USER_DEACTIVATED_BAN")));
        // Un 2FA pendiente no invalida la sesión: se resuelve con contraseña.
        assert!(!is_session_lost(&rpc(401, "SESSION_PASSWORD_NEEDED")));
        // Fallos de red o del servidor se reintentan.
        assert!(!is_session_lost(&rpc(500, "INTERNAL")));
        assert!(!is_session_lost(&rpc(420, "FLOOD_WAIT")));
    }

    #[test]
    fn el_backoff_crece_y_se_limita_a_treinta_segundos() {
        let esperas: Vec<u64> = (0..8).map(|n| reconnect_backoff(n).as_secs()).collect();
        assert_eq!(esperas, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn session_password_needed_se_convierte_en_2fa() {
        let outcome = import_error_outcome(&rpc(401, "SESSION_PASSWORD_NEEDED"), 1);
        assert!(matches!(outcome, QrOutcome::PasswordPending));
    }

    #[test]
    fn otros_errores_de_importacion_siguen_fallando() {
        let outcome = import_error_outcome(&rpc(401, "AUTH_KEY_UNREGISTERED"), 1);
        assert!(matches!(
            outcome,
            QrOutcome::Failed(message) if message.contains("centro de datos 1")
        ));
    }
}
