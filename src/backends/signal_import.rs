//! Importador de historial desde Signal Desktop.
//!
//! Signal Desktop guarda su base en SQLCipher y la clave en `config.json`. Silfo la
//! abre **en modo solo lectura**, mapea conversaciones/mensajes/adjuntos a sus tipos
//! de dominio y los inserta de forma idempotente en el almacén propio de Signal.

use crate::model::{ChatCategory, ChatId, ChatSession, MediaKind, MessageId, MockMessage};
use crate::storage::Storage;
use crate::util::{
    compute_initials, is_renderable_image_file, media_kind_from_path, pick_avatar_color_class,
    single_line_preview,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) struct ImportReport {
    pub(crate) chats: usize,
    pub(crate) messages: usize,
}

/// Importa el historial de Signal Desktop al almacén de Silfo.
pub(crate) fn import_signal_desktop(
    storage: &Storage,
    media_dir: &Path,
) -> Result<ImportReport, String> {
    let desktop_dir = locate_desktop_dir()?;
    import_from_dir(&desktop_dir, storage, media_dir)
}

fn import_from_dir(
    desktop_dir: &Path,
    storage: &Storage,
    media_dir: &Path,
) -> Result<ImportReport, String> {
    let db_path = desktop_dir.join("sql").join("db.sqlite");
    if !db_path.is_file() {
        return Err(format!(
            "No se encontró la base de Signal Desktop en {}",
            db_path.display()
        ));
    }

    let key = read_desktop_key(desktop_dir)?;
    let conn = open_desktop_db(&db_path, &key)?;

    let _ = fs::create_dir_all(media_dir);

    let mut conversations = import_conversations(&conn, storage)?;
    let mut by_desktop_id: HashMap<String, (ChatId, String)> = HashMap::new();
    for (desktop_id, chat) in &conversations {
        by_desktop_id.insert(
            desktop_id.clone(),
            (chat.id.clone(), chat.contact_name.clone()),
        );
    }
    let mut messages = 0usize;

    let mut statement = conn
        .prepare("SELECT * FROM messages")
        .map_err(|error| format!("No se pudo leer la tabla de mensajes: {error}"))?;
    let columns = column_map(&statement);
    let mut rows = statement
        .query([])
        .map_err(|error| format!("No se pudo consultar Signal Desktop: {error}"))?;

    while let Some(row) = rows
        .next()
        .map_err(|error| format!("Error leyendo mensajes de Signal Desktop: {error}"))?
    {
        if let Some((chat_id, message)) =
            map_message(row, &columns, &by_desktop_id, desktop_dir, media_dir)
            && storage.upsert_message(&chat_id, &message).is_ok()
        {
            messages += 1;
        }
    }

    // Signal Desktop conserva conversaciones antiguas sin mensajes. Importarlas
    // llenaría la lista de contactos fantasma que desaparecen al reconectar.
    let mut kept = 0usize;
    for (_, chat) in &conversations {
        let empty = storage
            .load_chat_history(&chat.id, 1)
            .map(|messages| messages.is_empty())
            .unwrap_or(false);
        if empty {
            let _ = storage.delete_chat(&chat.id);
        } else {
            kept += 1;
        }
    }
    conversations.clear();

    Ok(ImportReport {
        chats: kept,
        messages,
    })
}

fn import_conversations(
    conn: &Connection,
    storage: &Storage,
) -> Result<Vec<(String, ChatSession)>, String> {
    let mut statement = conn
        .prepare("SELECT * FROM conversations")
        .map_err(|error| format!("No se pudo leer la tabla de conversaciones: {error}"))?;
    let columns = column_map(&statement);
    let mut rows = statement
        .query([])
        .map_err(|error| format!("No se pudo consultar Signal Desktop: {error}"))?;

    let mut chats = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("Error leyendo conversaciones de Signal Desktop: {error}"))?
    {
        let Some(desktop_id) = text(row, &columns, "id") else {
            continue;
        };
        let Some(mut chat) = map_conversation(row, &columns) else {
            continue;
        };
        if storage.ensure_chat_metadata(&chat).is_ok() {
            chat.history_loaded = false;
            chats.push((desktop_id, chat));
        }
    }
    Ok(chats)
}

fn map_conversation(row: &Row<'_>, columns: &HashMap<String, usize>) -> Option<ChatSession> {
    let id = text(row, columns, "id")?;
    let json = json_value(row, columns, "json");

    let conversation_type = text(row, columns, "type")
        .or_else(|| json_text(json.as_ref(), "type"))
        .unwrap_or_else(|| "private".to_string());
    let group_id = text(row, columns, "groupId").or_else(|| json_text(json.as_ref(), "groupId"));
    let service_id =
        text(row, columns, "serviceId").or_else(|| json_text(json.as_ref(), "serviceId"));
    let e164 = text(row, columns, "e164").or_else(|| json_text(json.as_ref(), "e164"));
    let name = text(row, columns, "name")
        .or_else(|| json_text(json.as_ref(), "name"))
        .or_else(|| json_text(json.as_ref(), "profileName"))
        .or_else(|| text(row, columns, "profileName"));

    let is_group = conversation_type == "group" || group_id.is_some();

    let (chat_id, contact_name, category) = if is_group {
        let group = group_id.unwrap_or(id);
        (
            ChatId::new(format!("sg_group:{group}")),
            name.unwrap_or_else(|| "Grupo de Signal".to_string()),
            ChatCategory::GroupOrChannel,
        )
    } else {
        let identifier = service_id
            .or_else(|| {
                if looks_like_uuid(&id) {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .or(e164.clone())
            .unwrap_or(id);
        (
            ChatId::new(format!("sg_{identifier}")),
            name.or(e164)
                .unwrap_or_else(|| "Contacto de Signal".to_string()),
            ChatCategory::Direct,
        )
    };

    let initials = compute_initials(&contact_name);
    Some(ChatSession {
        id: chat_id,
        contact_name: contact_name.clone(),
        initials,
        service_name: "Signal".to_string(),
        service_badge: "S".to_string(),
        service_css_class: "service-signal".to_string(),
        avatar_color_class: pick_avatar_color_class(&contact_name),
        avatar_path: None,
        unread_count: 0,
        pinned: false,
        pinned_msg_id: None,
        pinned_preview: None,
        pinned_messages: Vec::new(),
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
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
        messages: Vec::new(),
    })
}

fn map_message(
    row: &Row<'_>,
    columns: &HashMap<String, usize>,
    chats: &HashMap<String, (ChatId, String)>,
    desktop_dir: &Path,
    media_dir: &Path,
) -> Option<(ChatId, MockMessage)> {
    let conversation_id = text(row, columns, "conversationId")?;
    let (chat_id, contact_name) = chats.get(&conversation_id)?;
    let chat_id = chat_id.clone();
    let contact_name = contact_name.clone();

    let json = json_value(row, columns, "json");
    if json_bool(json.as_ref(), "deletedForEveryone") == Some(true) {
        return None;
    }

    let timestamp = integer(row, columns, "sent_at")
        .or_else(|| integer(row, columns, "received_at"))
        .or_else(|| json_int(json.as_ref(), "sent_at"))
        .or_else(|| json_int(json.as_ref(), "timestamp"))?;
    if timestamp <= 0 {
        return None;
    }

    let outgoing = text(row, columns, "type")
        .or_else(|| json_text(json.as_ref(), "type"))
        .map(|value| value == "outgoing")
        .or_else(|| json_bool(json.as_ref(), "outgoing"))
        .unwrap_or(false);

    let body = text(row, columns, "body")
        .or_else(|| json_text(json.as_ref(), "body"))
        .unwrap_or_default();

    let (image_path, media_kind) =
        import_first_attachment(json.as_ref(), timestamp, desktop_dir, media_dir);
    if body.trim().is_empty() && image_path.is_none() {
        return None;
    }

    let (reply_to_id, reply_to_preview) = json
        .as_ref()
        .and_then(|value| value.get("quote"))
        .map(|quote| {
            let quote_id = quote.get("id").and_then(Value::as_i64).unwrap_or(0);
            let author = quote
                .get("author")
                .and_then(Value::as_str)
                .unwrap_or("Alguien");
            let text = quote.get("text").and_then(Value::as_str).unwrap_or("");
            (
                (quote_id > 0).then(|| MessageId::from_timestamp(quote_id)),
                Some(format!("{author}: {}", single_line_preview(text))),
            )
        })
        .unwrap_or((None, None));

    let reactions = json
        .as_ref()
        .and_then(|value| value.get("reactions"))
        .and_then(Value::as_array)
        .map(|items| {
            let mut counts: Vec<(String, i32)> = Vec::new();
            for item in items {
                if let Some(emoji) = item.get("emoji").and_then(Value::as_str) {
                    if let Some((_, count)) = counts.iter_mut().find(|(value, _)| value == emoji) {
                        *count += 1;
                    } else {
                        counts.push((emoji.to_string(), 1));
                    }
                }
            }
            counts
        })
        .unwrap_or_default();

    let author_id = text(row, columns, "sourceServiceId")
        .or_else(|| json_text(json.as_ref(), "sourceServiceId"))
        .or_else(|| text(row, columns, "source"));

    let preview_text = if body.trim().is_empty() {
        "📎 Adjunto".to_string()
    } else {
        single_line_preview(&body)
    };

    let message = MockMessage {
        id: MessageId::from_timestamp(timestamp),
        author_id,
        sender: if outgoing {
            "Tú".to_string()
        } else {
            contact_name
        },
        markup_text: if body.trim().is_empty() {
            String::new()
        } else {
            crate::util::escape_and_autolink_segment(&body)
        },
        preview_text,
        text: body,
        time: format_timestamp(timestamp),
        outgoing,
        edited: false,
        reply_to_id,
        reply_to_preview,
        media_state: if image_path.is_some() {
            crate::model::MediaDownloadState::Ready
        } else {
            crate::model::MediaDownloadState::NotStarted
        },
        image_path,
        media_kind,
        is_sticker: media_kind == MediaKind::Sticker,
        grouped_id: None,
        views: None,
        reactions,
        my_reaction: None,
        ttl_seconds: None,
        media_size: None,
        media_name: None,
        ephemeral_consumed: false,
    };

    Some((chat_id, message))
}

fn import_first_attachment(
    json: Option<&Value>,
    timestamp: i64,
    desktop_dir: &Path,
    media_dir: &Path,
) -> (Option<PathBuf>, MediaKind) {
    let Some(attachment) = json
        .and_then(|value| value.get("attachments"))
        .and_then(Value::as_array)
        .and_then(|items| items.first())
    else {
        return (None, MediaKind::None);
    };

    let content_type = attachment
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let file_name = attachment
        .get("fileName")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            attachment
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| Path::new(path).file_name())
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "adjunto".to_string());

    let relative = attachment.get("path").and_then(Value::as_str);
    let source = relative
        .map(|path| desktop_dir.join("attachments.noindex").join(path))
        .filter(|path| path.is_file())
        .or_else(|| {
            let candidate = desktop_dir.join("attachments.noindex").join(&file_name);
            candidate.is_file().then_some(candidate)
        });
    let Some(source) = source else {
        return (None, MediaKind::None);
    };

    let destination = media_dir.join(format!("{timestamp}-{file_name}"));
    if !destination.exists() && fs::copy(&source, &destination).is_err() {
        return (None, MediaKind::None);
    }

    let kind = if content_type.starts_with("image/") {
        if is_renderable_image_file(&destination) {
            MediaKind::Photo
        } else {
            MediaKind::None
        }
    } else if content_type.starts_with("video/") {
        MediaKind::Video
    } else if content_type.starts_with("audio/") {
        if file_name.to_ascii_lowercase().ends_with(".ogg") {
            MediaKind::Voice
        } else {
            MediaKind::Audio
        }
    } else {
        media_kind_from_path(&destination)
    };

    (Some(destination), kind)
}

fn open_desktop_db(db_path: &Path, key: &str) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("No se pudo abrir la base de Signal Desktop: {error}"))?;

    // Signal Desktop usa la clave hexadecimal como clave cruda de SQLCipher.
    conn.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
        .map_err(|error| format!("No se pudo aplicar la clave de Signal Desktop: {error}"))?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .map_err(|error| {
        format!(
            "La clave de Signal Desktop no abre la base (¿safeStorage o clave caducada?): {error}"
        )
    })?;
    Ok(conn)
}

fn locate_desktop_dir() -> Result<PathBuf, String> {
    if let Ok(path) = env::var("SILFO_SIGNAL_DESKTOP_DIR") {
        let path = PathBuf::from(path);
        if path.join("sql").join("db.sqlite").is_file() {
            return Ok(path);
        }
    }

    let home =
        env::var("HOME").map_err(|_| "No se pudo resolver el directorio HOME".to_string())?;
    let candidates = [
        PathBuf::from(&home).join(".config").join("Signal"),
        PathBuf::from(&home)
            .join(".var")
            .join("app")
            .join("org.signal.Signal")
            .join("config")
            .join("Signal"),
    ];

    candidates
        .into_iter()
        .find(|path| path.join("sql").join("db.sqlite").is_file())
        .ok_or_else(|| {
            "No se encontró Signal Desktop instalado (se buscó en ~/.config/Signal y en el Flatpak)"
                .to_string()
        })
}

fn read_desktop_key(desktop_dir: &Path) -> Result<String, String> {
    if let Ok(key) = env::var("SILFO_SIGNAL_DESKTOP_KEY") {
        return normalize_key(&key);
    }

    let config_path = desktop_dir.join("config.json");
    let content = fs::read_to_string(&config_path)
        .map_err(|error| format!("No se pudo leer {}: {error}", config_path.display()))?;
    let config: Value = serde_json::from_str(&content)
        .map_err(|error| format!("config.json de Signal Desktop inválido: {error}"))?;

    if let Some(key) = config.get("key").and_then(Value::as_str) {
        return normalize_key(key);
    }
    if config.get("encryptedKey").is_some() {
        return Err(
            "Signal Desktop cifró su clave con safeStorage. Exporta la clave con \
             SILFO_SIGNAL_DESKTOP_KEY=<64 hex> para importar el historial."
                .to_string(),
        );
    }

    Err("Signal Desktop no tiene una clave de base de datos en config.json".to_string())
}

fn normalize_key(key: &str) -> Result<String, String> {
    let key = key.trim().to_ascii_lowercase();
    if key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(key)
    } else {
        Err("La clave de Signal Desktop debe tener 64 caracteres hexadecimales".to_string())
    }
}

fn looks_like_uuid(value: &str) -> bool {
    value.len() == 36 && value.bytes().filter(|byte| *byte == b'-').count() == 4
}

fn format_timestamp(timestamp_ms: i64) -> String {
    use jiff::Timestamp;
    use jiff::tz::TimeZone;

    match Timestamp::from_millisecond(timestamp_ms) {
        Ok(timestamp) => {
            let local = timestamp.to_zoned(TimeZone::system());
            format!(
                "{:02}:{:02} · {:02}/{:02}/{:02}",
                local.hour(),
                local.minute(),
                local.day(),
                local.month(),
                local.year().rem_euclid(100)
            )
        }
        Err(_) => "Ahora".to_string(),
    }
}

fn column_map(statement: &rusqlite::Statement<'_>) -> HashMap<String, usize> {
    statement
        .column_names()
        .enumerate()
        .map(|(index, name)| (name.to_string(), index))
        .collect()
}

fn text(row: &Row<'_>, columns: &HashMap<String, usize>, name: &str) -> Option<String> {
    let index = *columns.get(name)?;
    match row.get_ref(index).ok()? {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        _ => None,
    }
}

fn integer(row: &Row<'_>, columns: &HashMap<String, usize>, name: &str) -> Option<i64> {
    let index = *columns.get(name)?;
    match row.get_ref(index).ok()? {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).parse().ok(),
        ValueRef::Real(value) => Some(value as i64),
        _ => None,
    }
}

fn json_value(row: &Row<'_>, columns: &HashMap<String, usize>, name: &str) -> Option<Value> {
    text(row, columns, name).and_then(|value| serde_json::from_str(&value).ok())
}

fn json_text(json: Option<&Value>, name: &str) -> Option<String> {
    json.and_then(|value| value.get(name))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn json_int(json: Option<&Value>, name: &str) -> Option<i64> {
    json.and_then(|value| value.get(name))
        .and_then(Value::as_i64)
}

fn json_bool(json: Option<&Value>, name: &str) -> Option<bool> {
    json.and_then(|value| value.get(name))
        .and_then(Value::as_bool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "silfo-import-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    #[ignore = "requiere Signal Desktop instalado en esta máquina"]
    fn la_base_real_de_signal_desktop_se_puede_leer() {
        let Ok(desktop) = locate_desktop_dir() else {
            eprintln!("Signal Desktop no está instalado; se omite la comprobación");
            return;
        };
        let key = read_desktop_key(&desktop).expect("debe haber una clave legible");
        let conn = open_desktop_db(&desktop.join("sql").join("db.sqlite"), &key)
            .expect("la base debe abrirse en solo lectura");
        let conversations: i64 = conn
            .query_row("SELECT count(*) FROM conversations", [], |row| row.get(0))
            .unwrap();
        let messages: i64 = conn
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert!(conversations > 0, "debe haber conversaciones");
        println!("Signal Desktop: {conversations} conversaciones, {messages} mensajes");
    }

    #[test]
    #[ignore = "requiere Signal Desktop instalado en esta máquina"]
    fn importa_la_base_real_en_un_almacen_temporal() {
        let Ok(desktop) = locate_desktop_dir() else {
            eprintln!("Signal Desktop no está instalado; se omite la importación");
            return;
        };
        let storage_dir = temp_dir("real-storage");
        let media_dir = temp_dir("real-media");
        let storage =
            Storage::open_with_key_path("signal", &storage_dir.join("storage.sqlite"), &[7u8; 32])
                .unwrap();

        let report =
            import_from_dir(&desktop, &storage, &media_dir).expect("la importación debe funcionar");
        assert!(report.chats > 0 && report.messages > 0);
        println!(
            "Importación real: {} chats, {} mensajes",
            report.chats, report.messages
        );

        let _ = fs::remove_dir_all(storage_dir);
        let _ = fs::remove_dir_all(media_dir);
    }

    #[test]
    fn importa_conversaciones_mensajes_citas_reacciones_y_adjuntos() {
        let desktop = temp_dir("desktop");
        fs::create_dir_all(desktop.join("sql")).unwrap();
        fs::create_dir_all(desktop.join("attachments.noindex").join("ab")).unwrap();

        let key_hex = "0f".repeat(32);
        fs::write(
            desktop.join("config.json"),
            format!(r#"{{"key":"{key_hex}"}}"#),
        )
        .unwrap();

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.resize(64, 0);
        fs::write(
            desktop
                .join("attachments.noindex")
                .join("ab")
                .join("pic.png"),
            &png,
        )
        .unwrap();

        {
            let conn = Connection::open(desktop.join("sql").join("db.sqlite")).unwrap();
            conn.execute_batch(&format!("PRAGMA key = \"x'{key_hex}'\";"))
                .unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE conversations (
                    id TEXT PRIMARY KEY, type TEXT, serviceId TEXT, e164 TEXT,
                    groupId TEXT, name TEXT, json TEXT
                );
                CREATE TABLE messages (
                    id TEXT, conversationId TEXT, type TEXT, body TEXT,
                    sent_at INTEGER, sourceServiceId TEXT, json TEXT
                );
                INSERT INTO conversations VALUES
                    ('uuid-ana','private','uuid-ana','+57311',NULL,'Ana',NULL);
                INSERT INTO conversations VALUES
                    ('g1','group',NULL,NULL,'g1','Familia',NULL);
                INSERT INTO messages VALUES
                    ('m1','uuid-ana','incoming','Hola',1700000000000,'uuid-ana',NULL);
                INSERT INTO messages VALUES
                    ('m2','uuid-ana','outgoing','Respuesta',1700000001000,NULL,
                     '{"quote":{"id":1700000000000,"author":"uuid-ana","text":"Hola"},"reactions":[{"emoji":"👍"}]}');
                INSERT INTO messages VALUES
                    ('m3','g1','incoming','',1700000002000,'uuid-beto',
                     '{"attachments":[{"path":"ab/pic.png","fileName":"pic.png","contentType":"image/png"}]}');
                "#,
            )
            .unwrap();
        }

        let storage_dir = temp_dir("storage");
        let storage =
            Storage::open_with_key_path("signal", &storage_dir.join("storage.sqlite"), &[5u8; 32])
                .unwrap();
        let media_dir = temp_dir("media");

        let report = import_from_dir(&desktop, &storage, &media_dir).unwrap();
        assert_eq!(report.chats, 2);
        assert_eq!(report.messages, 3);

        let chats = storage.load_chats_with_recent_messages().unwrap();
        assert_eq!(chats.len(), 2);

        let history = storage
            .load_chat_history(&ChatId::new("sg_uuid-ana"), 100)
            .unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(
            history[1].reply_to_id,
            Some(MessageId::from_timestamp(1_700_000_000_000))
        );
        assert_eq!(history[1].reactions, vec![("👍".to_string(), 1)]);

        let group = storage
            .load_chat_history(&ChatId::new("sg_group:g1"), 100)
            .unwrap();
        assert_eq!(group.len(), 1);
        assert_eq!(group[0].media_kind, MediaKind::Photo);
        assert!(group[0].image_path.as_ref().unwrap().is_file());

        // Importar dos veces no duplica mensajes.
        let report = import_from_dir(&desktop, &storage, &media_dir).unwrap();
        assert_eq!(report.messages, 3);
        assert_eq!(
            storage
                .load_chat_history(&ChatId::new("sg_uuid-ana"), 100)
                .unwrap()
                .len(),
            2
        );

        let _ = fs::remove_dir_all(desktop);
        let _ = fs::remove_dir_all(storage_dir);
        let _ = fs::remove_dir_all(media_dir);
    }
}
