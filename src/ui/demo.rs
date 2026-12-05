//! Datos de demostración para validar la UI sin red (`SILFO_MOCK=1`).
//!
//! Cubre texto, respuestas citadas, ediciones, reacciones, fotos, álbumes,
//! stickers, audio, vídeo y notas de voz usando archivos reales en caché.

use crate::config::PersistedConfig;
use crate::model::{
    ChatCategory, ChatId, ChatSession, MediaDownloadState, MediaKind, MessageId, MockMessage,
};
use crate::util::{compute_initials, escape_and_autolink_segment, pick_avatar_color_class};
use gdk_pixbuf::Colorspace;
use std::fs;
use std::path::PathBuf;

pub(crate) fn sessions() -> Vec<ChatSession> {
    let image_a = demo_image("demo-a.png", 0x4f, 0x8a, 0xff);
    let image_b = demo_image("demo-b.png", 0xff, 0x8a, 0x4f);
    let image_c = demo_image("demo-c.png", 0x62, 0xc8, 0x7a);
    let voice = demo_file("demo-voz.ogg", b"OggS-demo");
    let video = demo_file("demo-video.mp4", b"demo-video");
    let sticker = demo_image("demo-sticker.png", 0xff, 0xd1, 0x66);

    vec![
        chat(
            "mock_ana",
            "Ana (demo)",
            "Telegram",
            "T",
            "service-telegram",
            ChatCategory::Direct,
            vec![
                message(
                    1,
                    "Ana",
                    "Hola 👋 ¿cómo va todo?",
                    "10:01",
                    false,
                    None,
                    None,
                ),
                message(
                    2,
                    "Tú",
                    "Todo bien, probando Silfo",
                    "10:02",
                    true,
                    None,
                    None,
                ),
                message(
                    3,
                    "Ana",
                    "Mira esta foto",
                    "10:03",
                    false,
                    image_a.clone(),
                    Some(MediaKind::Photo),
                ),
                message(4, "Tú", "Te respondo a esto", "10:04", true, None, None)
                    .with_reply(Some(MessageId::from(3)), Some("Ana: Mira esta foto".into())),
                album_message(5, image_b.clone(), 900),
                album_message(6, image_c.clone(), 900),
                message(
                    7,
                    "Ana",
                    "Y este sticker",
                    "10:06",
                    false,
                    sticker.clone(),
                    Some(MediaKind::Sticker),
                ),
                message(
                    8,
                    "Ana",
                    "",
                    "10:07",
                    false,
                    voice.clone(),
                    Some(MediaKind::Voice),
                )
                .with_preview("🎙️ Nota de voz"),
                message(
                    9,
                    "Tú",
                    "Vídeo de prueba",
                    "10:08",
                    true,
                    video.clone(),
                    Some(MediaKind::Video),
                ),
                message(10, "Ana", "Mensaje editado", "10:09", false, None, None)
                    .with_edited()
                    .with_reactions(vec![("👍".into(), 3), ("🔥".into(), 1)]),
            ],
        ),
        chat(
            "mock_equipo",
            "Equipo (demo)",
            "Signal",
            "S",
            "service-signal",
            ChatCategory::GroupOrChannel,
            vec![
                message(1, "Marta", "Reunión a las 5", "09:30", false, None, None),
                message(2, "Tú", "Perfecto", "09:31", true, None, None)
                    .with_reactions(vec![("👍".into(), 2)]),
                message(3, "Luis", "Adjunto la nota", "09:32", false, None, None).with_reply(
                    Some(MessageId::from(1)),
                    Some("Marta: Reunión a las 5".into()),
                ),
            ],
        ),
        chat(
            "mock_nico",
            "Nico (demo)",
            "Signal",
            "S",
            "service-signal",
            ChatCategory::Direct,
            vec![
                message(
                    1,
                    "Nico",
                    "Te mando un audio",
                    "08:15",
                    false,
                    voice,
                    Some(MediaKind::Voice),
                )
                .with_preview("🎙️ Nota de voz"),
                message(2, "Tú", "Escuchado", "08:16", true, None, None),
            ],
        ),
        // Chat de Telegram para validar visualmente los estados terminales de
        // descarga sin depender de la red (SILFO_MOCK=1).
        chat(
            "tg_demo_media",
            "Soporte (demo)",
            "Telegram",
            "T",
            "service-telegram",
            ChatCategory::Direct,
            {
                let mut failed = message(
                    1,
                    "Soporte",
                    "Esta foto no cargó",
                    "11:01",
                    false,
                    None,
                    Some(MediaKind::Photo),
                );
                failed.media_state = MediaDownloadState::Failed;
                failed.media_size = Some(2_400_000);
                let mut queued = message(
                    2,
                    "Soporte",
                    "",
                    "11:02",
                    false,
                    None,
                    Some(MediaKind::Voice),
                );
                queued.media_state = MediaDownloadState::Queued;
                queued.preview_text = "🎙️ Nota de voz".to_string();
                let mut sent = message(
                    3,
                    "Tú",
                    "Prueba de estado correcto",
                    "11:03",
                    true,
                    image_a,
                    Some(MediaKind::Photo),
                );
                sent.media_state = MediaDownloadState::Ready;
                vec![failed, queued, sent]
            },
        ),
    ]
}

fn chat(
    id: &str,
    name: &str,
    service: &str,
    badge: &str,
    css: &str,
    category: ChatCategory,
    messages: Vec<MockMessage>,
) -> ChatSession {
    let last_id = messages
        .iter()
        .map(|message| message.id.as_i64())
        .max()
        .unwrap_or(0);
    ChatSession {
        id: ChatId::new(id),
        contact_name: name.to_string(),
        initials: compute_initials(name),
        service_name: service.to_string(),
        service_badge: badge.to_string(),
        service_css_class: css.to_string(),
        avatar_color_class: pick_avatar_color_class(name),
        avatar_path: None,
        unread_count: 0,
        pinned: false,
        pinned_msg_id: None,
        pinned_preview: None,
        pinned_messages: Vec::new(),
        read_inbox_max_id: last_id,
        read_outbox_max_id: last_id,
        unread_divider_max_id: None,
        forced_unread: false,
        dismissed: false,
        history_loaded: true,
        category,
        archived: false,
        muted: false,
        mute_until: None,
        folder_id: None,
        presence: None,
        messages,
    }
}

fn message(
    id: i32,
    sender: &str,
    text: &str,
    time: &str,
    outgoing: bool,
    image_path: Option<PathBuf>,
    media_kind: Option<MediaKind>,
) -> MockMessage {
    let media_state = if image_path.is_some() {
        crate::model::MediaDownloadState::Ready
    } else {
        crate::model::MediaDownloadState::NotStarted
    };
    MockMessage {
        id: MessageId::from(id),
        author_id: None,
        sender: sender.to_string(),
        text: text.to_string(),
        markup_text: if text.is_empty() {
            String::new()
        } else {
            escape_and_autolink_segment(text)
        },
        preview_text: if text.is_empty() {
            "📎 Adjunto".to_string()
        } else {
            text.to_string()
        },
        time: time.to_string(),
        outgoing,
        edited: false,
        reply_to_id: None,
        reply_to_preview: None,
        image_path,
        media_kind: media_kind.unwrap_or(MediaKind::None),
        media_state,
        is_sticker: media_kind == Some(MediaKind::Sticker),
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

fn album_message(id: i32, image: Option<PathBuf>, grouped_id: i64) -> MockMessage {
    let mut message = message(id, "Ana", "", "10:05", false, image, Some(MediaKind::Photo));
    message.grouped_id = Some(grouped_id);
    message.preview_text = "📷 Foto".to_string();
    message
}

impl MockMessage {
    fn with_reply(mut self, id: Option<MessageId>, preview: Option<String>) -> Self {
        self.reply_to_id = id;
        self.reply_to_preview = preview;
        self
    }

    fn with_edited(mut self) -> Self {
        self.edited = true;
        self
    }

    fn with_reactions(mut self, reactions: Vec<(String, i32)>) -> Self {
        self.reactions = reactions;
        self
    }

    fn with_preview(mut self, preview: &str) -> Self {
        self.preview_text = preview.to_string();
        self
    }
}

fn demo_image(name: &str, red: u8, green: u8, blue: u8) -> Option<PathBuf> {
    let path = demo_dir().join(name);
    if path.exists() {
        return Some(path);
    }
    let pixbuf = gdk_pixbuf::Pixbuf::new(Colorspace::Rgb, false, 8, 320, 200)?;
    let color = ((red as u32) << 24) | ((green as u32) << 16) | ((blue as u32) << 8) | 0xff;
    pixbuf.fill(color);
    pixbuf.savev(&path, "png", &[]).ok()?;
    Some(path)
}

fn demo_file(name: &str, contents: &[u8]) -> Option<PathBuf> {
    let path = demo_dir().join(name);
    if !path.exists() {
        fs::write(&path, contents).ok()?;
    }
    Some(path)
}

fn demo_dir() -> PathBuf {
    let dir = PersistedConfig::service_cache_dir("mock");
    let _ = fs::create_dir_all(&dir);
    dir
}
