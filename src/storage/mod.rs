//! Almacén persistente independiente por servicio.
//!
//! Cada motor abre su propia base SQLCipher bajo `~/.local/share/silfo/<servicio>/`.
//! La clave se obtiene del Keyring del sistema (o de un archivo `0600` de respaldo).
//! La UI y los motores solo ven chats y mensajes; el cifrado y el esquema quedan aquí.

#![allow(dead_code)] // Los motores reales se conectan al almacén en la etapa A4.

mod key;
mod schema;

use crate::config::PersistedConfig;
use crate::model::{
    ChatCategory, ChatId, ChatSession, MediaDownloadState, MediaKind, MessageId, MockMessage,
};
use crate::util::compute_initials;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) use key::StorageKey;

/// Errores del almacén. Se traducen a avisos de la UI en la capa del motor.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StorageError {
    #[error("Error de base de datos: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("Error de E/S: {0}")]
    Io(#[from] std::io::Error),
    #[error("La clave no descifra el almacén de {service}; los datos no se tocarán")]
    WrongKey { service: String },
    #[error("No se pudo preparar el almacén de {service}: {message}")]
    Unavailable { service: String, message: String },
}

/// Base de datos cifrada de un servicio.
pub(crate) struct Storage {
    service: String,
    conn: Connection,
}

impl Storage {
    /// Abre (o crea) el almacén del servicio en su directorio privado.
    pub(crate) fn open(service: &str) -> Result<Self, StorageError> {
        let dir = PersistedConfig::service_data_dir(service);
        let key = key::resolve_key(service, &dir)?;
        Self::open_with_key_path(service, &dir.join("storage.sqlite"), &key)
    }

    /// Abre una base concreta con una clave conocida. Útil para pruebas y para
    /// migraciones controladas.
    pub(crate) fn open_with_key_path(
        service: &str,
        path: &Path,
        key: &StorageKey,
    ) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)?;
        conn.key(None::<&str>, key.as_slice(), false)?;

        // La primera lectura tras `key` es la que detecta una clave incorrecta.
        match conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::NotADatabase =>
            {
                return Err(StorageError::WrongKey {
                    service: service.to_string(),
                });
            }
            Err(error) => return Err(error.into()),
        }

        conn.execute_batch(
            "PRAGMA cipher_memory_security = ON;\
             PRAGMA foreign_keys = ON;\
             PRAGMA busy_timeout = 5000;\
             PRAGMA journal_mode = WAL;",
        )?;
        conn.execute_batch(schema::CREATE_SCHEMA)?;
        // v2 añade la identidad del autor, necesaria para citas y reacciones de Signal.
        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < 2 {
            // En una base recién creada la columna ya existe y el ALTER falla sin daño.
            let _ = conn.execute_batch("ALTER TABLE messages ADD COLUMN author_id TEXT;");
        }
        if version < 3 {
            let _ = conn
                .execute_batch("ALTER TABLE chats ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;");
        }
        if version < 4 {
            let _ = conn.execute_batch(
                "ALTER TABLE chats ADD COLUMN pinned_msg_id TEXT;
                 ALTER TABLE messages ADD COLUMN ttl_seconds INTEGER;
                 ALTER TABLE messages ADD COLUMN media_size INTEGER;
                 ALTER TABLE messages ADD COLUMN media_name TEXT;
                 ALTER TABLE messages ADD COLUMN ephemeral_consumed INTEGER NOT NULL DEFAULT 0;",
            );
        }
        if version < 5 {
            // v5 separa archivo y silencio, que antes compartían una sola columna.
            let _ = conn.execute_batch(
                "ALTER TABLE chats ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE chats ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE chats ADD COLUMN mute_until INTEGER;
                 ALTER TABLE chats ADD COLUMN folder_id INTEGER;
                 ALTER TABLE messages ADD COLUMN my_reaction TEXT;",
            );
            let has_legacy = conn
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('chats') WHERE name = 'archived_or_muted'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;
            if has_legacy {
                let _ = conn.execute_batch(
                    "UPDATE chats SET archived = archived_or_muted, muted = archived_or_muted;",
                );
            }
        }
        conn.execute_batch(&format!(
            "PRAGMA user_version = {};",
            schema::SCHEMA_VERSION
        ))?;

        secure_storage_files(path);

        Ok(Self {
            service: service.to_string(),
            conn,
        })
    }

    pub(crate) fn service(&self) -> &str {
        &self.service
    }

    /// Inserta o actualiza metadatos del chat. Los mensajes se guardan aparte.
    pub(crate) fn upsert_chat(&self, chat: &ChatSession) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO chats (
                id, contact_name, service_name, service_badge, service_css_class,
                avatar_color_class, avatar_path, category, unread_count,
                read_inbox_max_id, read_outbox_max_id, unread_divider_max_id,
                forced_unread, dismissed, history_loaded, archived, muted, mute_until,
                folder_id, pinned, pinned_msg_id, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
            ON CONFLICT(id) DO UPDATE SET
                contact_name = excluded.contact_name,
                service_name = excluded.service_name,
                service_badge = excluded.service_badge,
                service_css_class = excluded.service_css_class,
                avatar_color_class = excluded.avatar_color_class,
                avatar_path = excluded.avatar_path,
                category = excluded.category,
                unread_count = excluded.unread_count,
                read_inbox_max_id = excluded.read_inbox_max_id,
                read_outbox_max_id = excluded.read_outbox_max_id,
                unread_divider_max_id = excluded.unread_divider_max_id,
                forced_unread = excluded.forced_unread,
                dismissed = excluded.dismissed,
                history_loaded = excluded.history_loaded,
                archived = excluded.archived,
                muted = excluded.muted,
                mute_until = excluded.mute_until,
                folder_id = excluded.folder_id,
                pinned = excluded.pinned,
                pinned_msg_id = excluded.pinned_msg_id,
                updated_at = excluded.updated_at",
            params![
                chat.id.as_str(),
                chat.contact_name,
                chat.service_name,
                chat.service_badge,
                chat.service_css_class,
                chat.avatar_color_class,
                chat.avatar_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                category_str(chat.category),
                chat.unread_count,
                chat.read_inbox_max_id,
                chat.read_outbox_max_id,
                chat.unread_divider_max_id,
                bool_int(chat.forced_unread),
                bool_int(chat.dismissed),
                bool_int(chat.history_loaded),
                bool_int(chat.archived),
                bool_int(chat.muted),
                chat.mute_until,
                chat.folder_id,
                bool_int(chat.pinned),
                chat.pinned_msg_id.as_ref().map(MessageId::as_str),
                now_millis(),
            ],
        )?;
        Ok(())
    }

    /// Inserta o actualiza un mensaje. La clave compuesta es `(chat_id, msg_id)`.
    pub(crate) fn upsert_message(
        &self,
        chat_id: &ChatId,
        message: &MockMessage,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO messages (
                chat_id, msg_id, sender, text, markup_text, preview_text, time_label,
                outgoing, edited, reply_to_id, reply_to_preview, media_path, media_kind,
                is_sticker, grouped_id, views, reactions_json, my_reaction, author_id,
                ttl_seconds, media_size, media_name, ephemeral_consumed
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)
            ON CONFLICT(chat_id, msg_id) DO UPDATE SET
                sender = excluded.sender,
                text = excluded.text,
                markup_text = excluded.markup_text,
                preview_text = excluded.preview_text,
                time_label = excluded.time_label,
                outgoing = excluded.outgoing,
                edited = excluded.edited,
                reply_to_id = excluded.reply_to_id,
                reply_to_preview = excluded.reply_to_preview,
                media_path = excluded.media_path,
                media_kind = excluded.media_kind,
                is_sticker = excluded.is_sticker,
                grouped_id = excluded.grouped_id,
                views = excluded.views,
                reactions_json = excluded.reactions_json,
                my_reaction = excluded.my_reaction,
                author_id = excluded.author_id,
                ttl_seconds = excluded.ttl_seconds,
                media_size = excluded.media_size,
                media_name = excluded.media_name,
                ephemeral_consumed = excluded.ephemeral_consumed",
            params![
                chat_id.as_str(),
                message.id.as_str(),
                message.sender,
                message.text,
                message.markup_text,
                message.preview_text,
                message.time,
                bool_int(message.outgoing),
                bool_int(message.edited),
                message.reply_to_id.as_ref().map(MessageId::as_str),
                message.reply_to_preview,
                message
                    .image_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                media_kind_str(message.media_kind),
                bool_int(message.is_sticker),
                message.grouped_id,
                message.views,
                serde_json::to_string(&message.reactions).unwrap_or_else(|_| "[]".to_string()),
                message.my_reaction,
                message.author_id,
                message.ttl_seconds,
                message.media_size.map(|size| size as i64),
                message.media_name,
                bool_int(message.ephemeral_consumed),
            ],
        )?;
        Ok(())
    }

    /// Guarda la ruta final de un medio ya validado sin reescribir todo el
    /// mensaje. Evita que la siguiente carga del historial muestre la tarjeta
    /// de descarga aunque el archivo ya esté en caché.
    pub(crate) fn set_message_media_path(
        &self,
        chat_id: &ChatId,
        msg_id: &MessageId,
        path: &std::path::Path,
        kind: MediaKind,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE messages SET media_path = ?1, media_kind = ?2 WHERE chat_id = ?3 AND msg_id = ?4",
            params![
                path.to_string_lossy().into_owned(),
                media_kind_str(kind),
                chat_id.as_str(),
                msg_id.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Chats ordenados por actividad reciente, sin cargar sus mensajes.
    pub(crate) fn load_chats(&self) -> Result<Vec<ChatSession>, StorageError> {
        let mut statement = self.conn.prepare(
            "SELECT
                id, contact_name, service_name, service_badge, service_css_class,
                avatar_color_class, avatar_path, category, unread_count,
                read_inbox_max_id, read_outbox_max_id, unread_divider_max_id,
                forced_unread, dismissed, history_loaded, archived, muted, mute_until,
                folder_id, pinned, pinned_msg_id
             FROM chats ORDER BY updated_at DESC, id ASC",
        )?;
        let chats = statement
            .query_map([], chat_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(chats)
    }

    /// Chats con su último mensaje precargado para la vista previa de la lista.
    pub(crate) fn load_chats_with_recent_messages(&self) -> Result<Vec<ChatSession>, StorageError> {
        let mut chats = self.load_chats()?;
        for chat in &mut chats {
            if let Some(message) = self.last_message(&chat.id)? {
                chat.messages.push(message);
            }
        }
        Ok(chats)
    }

    /// Recupera un mensaje concreto para actualizarlo (por ejemplo, una reacción).
    pub(crate) fn get_message(
        &self,
        chat_id: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<MockMessage>, StorageError> {
        let message = self
            .conn
            .query_row(
                "SELECT
                    msg_id, sender, text, markup_text, preview_text, time_label,
                    outgoing, edited, reply_to_id, reply_to_preview, media_path,
                    media_kind, is_sticker, grouped_id, views, reactions_json, my_reaction, author_id,
                    ttl_seconds, media_size, media_name, ephemeral_consumed
                 FROM messages
                 WHERE chat_id = ?1 AND msg_id = ?2",
                params![chat_id.as_str(), message_id.as_str()],
                message_from_row,
            )
            .optional()?;
        Ok(message)
    }

    /// Historial de un chat, de más antiguo a más reciente. `limit` acota cuántos
    /// mensajes recientes se reconstruyen en memoria.
    pub(crate) fn load_chat_history(
        &self,
        chat_id: &ChatId,
        limit: usize,
    ) -> Result<Vec<MockMessage>, StorageError> {
        let mut statement = self.conn.prepare(
            "SELECT
                msg_id, sender, text, markup_text, preview_text, time_label,
                outgoing, edited, reply_to_id, reply_to_preview, media_path,
                media_kind, is_sticker, grouped_id, views, reactions_json, my_reaction, author_id,
                ttl_seconds, media_size, media_name, ephemeral_consumed
             FROM messages
             WHERE chat_id = ?1
             ORDER BY CAST(msg_id AS INTEGER) DESC, msg_id DESC
             LIMIT ?2",
        )?;
        let mut messages = statement
            .query_map(
                params![chat_id.as_str(), i64::try_from(limit).unwrap_or(i64::MAX)],
                message_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        messages.reverse();
        Ok(messages)
    }

    /// Mensajes anteriores a `before_id`, en orden ascendente. Se usa para paginar
    /// conversaciones largas sin reconstruir miles de widgets de golpe.
    pub(crate) fn load_chat_history_before(
        &self,
        chat_id: &ChatId,
        before_id: &MessageId,
        limit: usize,
    ) -> Result<Vec<MockMessage>, StorageError> {
        let mut statement = self.conn.prepare(
            "SELECT
                msg_id, sender, text, markup_text, preview_text, time_label,
                outgoing, edited, reply_to_id, reply_to_preview, media_path,
                media_kind, is_sticker, grouped_id, views, reactions_json, my_reaction, author_id,
                ttl_seconds, media_size, media_name, ephemeral_consumed
             FROM messages
             WHERE chat_id = ?1 AND CAST(msg_id AS INTEGER) < ?2
             ORDER BY CAST(msg_id AS INTEGER) DESC, msg_id DESC
             LIMIT ?3",
        )?;
        let mut messages = statement
            .query_map(
                params![
                    chat_id.as_str(),
                    before_id.as_i64(),
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                message_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        messages.reverse();
        Ok(messages)
    }

    /// Actualiza los marcadores de lectura sin reescribir el resto del chat.
    pub(crate) fn update_read_state(
        &self,
        chat_id: &ChatId,
        unread_count: u32,
        read_inbox_max_id: i64,
        read_outbox_max_id: i64,
        unread_divider_max_id: Option<i64>,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE chats SET
                unread_count = ?2,
                read_inbox_max_id = ?3,
                read_outbox_max_id = ?4,
                unread_divider_max_id = ?5,
                updated_at = ?6
             WHERE id = ?1",
            params![
                chat_id.as_str(),
                unread_count,
                read_inbox_max_id,
                read_outbox_max_id,
                unread_divider_max_id,
                now_millis(),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn load_pinned_chat_ids(&self) -> Result<Vec<ChatId>, StorageError> {
        let mut statement = self
            .conn
            .prepare("SELECT id FROM chats WHERE pinned = 1 ORDER BY updated_at DESC")?;
        let ids = statement
            .query_map([], |row| Ok(ChatId::new(row.get::<_, String>(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    }

    /// Fija o desfija un chat (orden local, no se sincroniza con el servicio).
    pub(crate) fn set_pinned(&self, chat_id: &ChatId, pinned: bool) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE chats SET pinned = ?2, updated_at = ?3 WHERE id = ?1",
            params![chat_id.as_str(), bool_int(pinned), now_millis()],
        )?;
        Ok(())
    }

    /// Actualiza el mensaje fijado del diálogo (no toca el orden de la lista).
    pub(crate) fn set_pinned_message(
        &self,
        chat_id: &ChatId,
        msg_id: Option<&MessageId>,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE chats SET pinned_msg_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![
                chat_id.as_str(),
                msg_id.map(MessageId::as_str),
                now_millis()
            ],
        )?;
        Ok(())
    }

    /// Marca una multimedia efímera como consumida para que no se pueda reabrir.
    pub(crate) fn mark_ephemeral_consumed(
        &self,
        chat_id: &ChatId,
        message_id: &MessageId,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE messages SET ephemeral_consumed = 1, media_path = NULL
             WHERE chat_id = ?1 AND msg_id = ?2",
            params![chat_id.as_str(), message_id.as_str()],
        )?;
        Ok(())
    }

    /// IDs de mensajes efímeros ya consumidos en un chat. Se usa para fusionar
    /// tombstones al recargar el historial desde el servicio.
    pub(crate) fn load_consumed_message_ids(
        &self,
        chat_id: &ChatId,
    ) -> Result<std::collections::HashSet<MessageId>, StorageError> {
        let mut statement = self
            .conn
            .prepare("SELECT msg_id FROM messages WHERE chat_id = ?1 AND ephemeral_consumed = 1")?;
        let ids = statement
            .query_map(params![chat_id.as_str()], |row| {
                Ok(MessageId::from(row.get::<_, String>(0)?))
            })?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        Ok(ids)
    }

    /// Actualiza los estados locales que no dependen de un recuento de mensajes.
    pub(crate) fn set_chat_flags(
        &self,
        chat_id: &ChatId,
        archived: bool,
        muted: bool,
        dismissed: bool,
        forced_unread: bool,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE chats SET
                archived = ?2,
                muted = ?3,
                dismissed = ?4,
                forced_unread = ?5,
                updated_at = ?6
             WHERE id = ?1",
            params![
                chat_id.as_str(),
                bool_int(archived),
                bool_int(muted),
                bool_int(dismissed),
                bool_int(forced_unread),
                now_millis(),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn delete_message(
        &self,
        chat_id: &ChatId,
        message_id: &MessageId,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "DELETE FROM messages WHERE chat_id = ?1 AND msg_id = ?2",
            params![chat_id.as_str(), message_id.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn clear_chat(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.conn.execute(
            "DELETE FROM messages WHERE chat_id = ?1",
            params![chat_id.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn delete_chat(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.conn
            .execute("DELETE FROM chats WHERE id = ?1", params![chat_id.as_str()])?;
        Ok(())
    }

    /// Garantiza que el chat exista sin pisar contadores locales (no leídos, archivo).
    pub(crate) fn ensure_chat_metadata(&self, chat: &ChatSession) -> Result<(), StorageError> {
        let exists = self
            .conn
            .query_row(
                "SELECT 1 FROM chats WHERE id = ?1",
                params![chat.id.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        if exists {
            self.conn.execute(
                "UPDATE chats SET
                    contact_name = ?2,
                    service_name = ?3,
                    service_badge = ?4,
                    service_css_class = ?5,
                    avatar_color_class = ?6,
                    avatar_path = ?7,
                    category = ?8
                 WHERE id = ?1",
                params![
                    chat.id.as_str(),
                    chat.contact_name,
                    chat.service_name,
                    chat.service_badge,
                    chat.service_css_class,
                    chat.avatar_color_class,
                    chat.avatar_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    category_str(chat.category),
                ],
            )?;
        } else {
            self.upsert_chat(chat)?;
        }
        Ok(())
    }

    /// Guarda un mensaje y actualiza los contadores del chat en una sola operación.
    /// Los mensajes repetidos (mismo `(chat_id, msg_id)`) no vuelven a sumar no leídos.
    pub(crate) fn store_message(
        &self,
        chat_id: &ChatId,
        message: &MockMessage,
    ) -> Result<(), StorageError> {
        let existed = self
            .conn
            .query_row(
                "SELECT 1 FROM messages WHERE chat_id = ?1 AND msg_id = ?2",
                params![chat_id.as_str(), message.id.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        self.upsert_message(chat_id, message)?;
        if existed {
            return Ok(());
        }

        if message.outgoing {
            self.conn.execute(
                "UPDATE chats SET
                    unread_count = 0,
                    read_inbox_max_id = MAX(read_inbox_max_id, ?2),
                    unread_divider_max_id = NULL,
                    updated_at = ?3
                 WHERE id = ?1",
                params![chat_id.as_str(), message.id.as_i64(), now_millis()],
            )?;
        } else {
            self.conn.execute(
                "UPDATE chats SET unread_count = unread_count + 1, updated_at = ?2
                 WHERE id = ?1",
                params![chat_id.as_str(), now_millis()],
            )?;
        }
        Ok(())
    }

    /// Marca el chat como leído hasta su mensaje más reciente.
    pub(crate) fn mark_chat_read(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE chats SET
                unread_count = 0,
                read_inbox_max_id = MAX(
                    read_inbox_max_id,
                    COALESCE(
                        (SELECT MAX(CAST(msg_id AS INTEGER)) FROM messages WHERE chat_id = ?1),
                        0
                    )
                ),
                unread_divider_max_id = NULL,
                forced_unread = 0,
                updated_at = ?2
             WHERE id = ?1",
            params![chat_id.as_str(), now_millis()],
        )?;
        Ok(())
    }

    /// Guarda el alias `id heredado → id canónico` (por ejemplo `sg_<número>` → `sg_<ACI>`).
    pub(crate) fn upsert_alias(
        &self,
        alias_chat_id: &str,
        canonical_chat_id: &str,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO identity_aliases (alias_chat_id, canonical_chat_id)
             VALUES (?1, ?2)
             ON CONFLICT(alias_chat_id) DO UPDATE SET
                canonical_chat_id = excluded.canonical_chat_id",
            params![alias_chat_id, canonical_chat_id],
        )?;
        Ok(())
    }

    pub(crate) fn load_aliases(&self) -> Result<HashMap<String, String>, StorageError> {
        let mut statement = self
            .conn
            .prepare("SELECT alias_chat_id, canonical_chat_id FROM identity_aliases")?;
        let aliases = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(aliases)
    }

    /// Guarda un estado opaco del motor (por ejemplo, la sesión serializada de Telegram).
    pub(crate) fn put_state(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO app_state (key, value, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                value = excluded.value,
                updated_at = excluded.updated_at",
            params![key, value, now_millis()],
        )?;
        Ok(())
    }

    pub(crate) fn get_state(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let value = self
            .conn
            .query_row(
                "SELECT value FROM app_state WHERE key = ?1",
                params![key],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        Ok(value)
    }

    pub(crate) fn delete_state(&self, key: &str) -> Result<(), StorageError> {
        self.conn
            .execute("DELETE FROM app_state WHERE key = ?1", params![key])?;
        Ok(())
    }

    fn last_message(&self, chat_id: &ChatId) -> Result<Option<MockMessage>, StorageError> {
        let message = self
            .conn
            .query_row(
                "SELECT
                    msg_id, sender, text, markup_text, preview_text, time_label,
                    outgoing, edited, reply_to_id, reply_to_preview, media_path,
                    media_kind, is_sticker, grouped_id, views, reactions_json, my_reaction, author_id,
                    ttl_seconds, media_size, media_name, ephemeral_consumed
                 FROM messages
                 WHERE chat_id = ?1
                 ORDER BY CAST(msg_id AS INTEGER) DESC, msg_id DESC
                 LIMIT 1",
                params![chat_id.as_str()],
                message_from_row,
            )
            .optional()?;
        Ok(message)
    }
}

/// Ruta canónica del almacén de un servicio (sin abrirlo).
pub(crate) fn service_storage_path(service: &str) -> PathBuf {
    PersistedConfig::service_data_dir(service).join("storage.sqlite")
}

/// Borra solo el almacén y su clave; el resto de datos del servicio no se toca.
pub(crate) fn wipe_service_storage(service: &str) -> Result<(), StorageError> {
    key::forget_key(service);
    let dir = PersistedConfig::service_data_dir(service);
    wipe_dir(&dir)
}

fn wipe_dir(dir: &Path) -> Result<(), StorageError> {
    for name in [
        "storage.sqlite",
        "storage.sqlite-wal",
        "storage.sqlite-shm",
        ".storage.key",
    ] {
        let path = dir.join(name);
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn chat_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatSession> {
    let contact_name: String = row.get(1)?;
    let category: String = row.get(7)?;
    Ok(ChatSession {
        id: ChatId::new(row.get::<_, String>(0)?),
        initials: compute_initials(&contact_name),
        contact_name,
        service_name: row.get(2)?,
        service_badge: row.get(3)?,
        service_css_class: row.get(4)?,
        avatar_color_class: row.get(5)?,
        avatar_path: row.get::<_, Option<String>>(6)?.map(PathBuf::from),
        category: if category == "group" {
            ChatCategory::GroupOrChannel
        } else {
            ChatCategory::Direct
        },
        unread_count: row.get(8)?,
        read_inbox_max_id: row.get(9)?,
        read_outbox_max_id: row.get(10)?,
        unread_divider_max_id: row.get(11)?,
        forced_unread: row.get::<_, i64>(12)? != 0,
        dismissed: row.get::<_, i64>(13)? != 0,
        history_loaded: row.get::<_, i64>(14)? != 0,
        archived: row.get::<_, i64>(15)? != 0,
        muted: row.get::<_, i64>(16)? != 0,
        mute_until: row.get(17)?,
        folder_id: row.get(18)?,
        presence: None,
        pinned: row.get::<_, i64>(19)? != 0,
        pinned_msg_id: row.get::<_, Option<String>>(20)?.map(MessageId::from),
        pinned_preview: None,
        pinned_messages: Vec::new(),
        messages: Vec::new(),
    })
}

fn message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MockMessage> {
    let reactions_json: String = row.get(15)?;
    Ok(MockMessage {
        id: MessageId::from(row.get::<_, String>(0)?),
        author_id: row.get::<_, Option<String>>(17)?,
        sender: row.get(1)?,
        text: row.get(2)?,
        markup_text: row.get(3)?,
        preview_text: row.get(4)?,
        time: row.get(5)?,
        outgoing: row.get::<_, i64>(6)? != 0,
        edited: row.get::<_, i64>(7)? != 0,
        reply_to_id: row.get::<_, Option<String>>(8)?.map(MessageId::from),
        reply_to_preview: row.get(9)?,
        image_path: row.get::<_, Option<String>>(10)?.map(PathBuf::from),
        media_kind: media_kind_from_str(&row.get::<_, String>(11)?),
        // El estado se deduce al cargar: el archivo puede haber sido podado o
        // reparado desde la última sesión. Nunca se persiste.
        media_state: MediaDownloadState::NotStarted,
        is_sticker: row.get::<_, i64>(12)? != 0,
        grouped_id: row.get(13)?,
        views: row.get(14)?,
        reactions: serde_json::from_str(&reactions_json).unwrap_or_default(),
        my_reaction: row.get(16)?,
        ttl_seconds: row.get(18)?,
        media_size: row.get::<_, Option<i64>>(19)?.map(|size| size as u64),
        media_name: row.get(20)?,
        ephemeral_consumed: row.get::<_, i64>(21)? != 0,
    })
}

fn category_str(category: ChatCategory) -> &'static str {
    match category {
        ChatCategory::Direct => "direct",
        ChatCategory::GroupOrChannel => "group",
    }
}

fn media_kind_str(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::None => "none",
        MediaKind::Photo => "photo",
        MediaKind::Sticker => "sticker",
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
        MediaKind::Voice => "voice",
    }
}

fn media_kind_from_str(value: &str) -> MediaKind {
    match value {
        "photo" => MediaKind::Photo,
        "sticker" => MediaKind::Sticker,
        "video" => MediaKind::Video,
        "audio" => MediaKind::Audio,
        "voice" => MediaKind::Voice,
        _ => MediaKind::None,
    }
}

/// SQLite crea `-wal` y `-shm` con el umask del proceso; se fuerzan a `0600`
/// junto con la base principal para que ningún otro usuario pueda leerlos.
#[cfg(unix)]
fn secure_storage_files(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    for candidate in storage_sidecars(path) {
        if candidate.exists() {
            let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(not(unix))]
fn secure_storage_files(_path: &Path) {}

fn storage_sidecars(path: &Path) -> [PathBuf; 3] {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    [path.to_path_buf(), PathBuf::from(wal), PathBuf::from(shm)]
}

fn bool_int(value: bool) -> i64 {
    i64::from(value)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "silfo-storage-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn chat(id: &str, name: &str) -> ChatSession {
        ChatSession {
            id: ChatId::new(id),
            contact_name: name.to_string(),
            initials: compute_initials(name),
            service_name: "Signal".to_string(),
            service_badge: "S".to_string(),
            service_css_class: "service-signal".to_string(),
            avatar_color_class: "avatar-color-0".to_string(),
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
            category: ChatCategory::Direct,
            archived: false,
            muted: false,
            mute_until: None,
            folder_id: None,
            presence: None,
            messages: Vec::new(),
        }
    }

    fn message(id: &str, text: &str) -> MockMessage {
        MockMessage {
            id: MessageId::from(id),
            author_id: Some("+57311".to_string()),
            sender: "Ana".to_string(),
            text: text.to_string(),
            markup_text: text.to_string(),
            preview_text: text.to_string(),
            time: "10:00".to_string(),
            outgoing: false,
            edited: false,
            reply_to_id: None,
            reply_to_preview: None,
            image_path: None,
            media_kind: MediaKind::None,
            media_state: MediaDownloadState::NotStarted,
            is_sticker: false,
            grouped_id: None,
            views: None,
            reactions: vec![("👍".to_string(), 2)],
            my_reaction: None,
            ttl_seconds: None,
            media_size: None,
            media_name: None,
            ephemeral_consumed: false,
        }
    }

    #[test]
    fn escribe_lee_y_actualiza_en_dos_almacenes_aislados() {
        let dir_tg = temp_dir("tg");
        let dir_sg = temp_dir("sg");
        let key = [7u8; 32];

        let telegram =
            Storage::open_with_key_path("telegram", &dir_tg.join("storage.sqlite"), &key)
                .expect("telegram debe abrirse");
        let signal = Storage::open_with_key_path("signal", &dir_sg.join("storage.sqlite"), &key)
            .expect("signal debe abrirse");

        telegram.upsert_chat(&chat("tg_1", "Ana")).unwrap();
        telegram
            .upsert_message(&ChatId::new("tg_1"), &message("10", "hola"))
            .unwrap();
        signal.upsert_chat(&chat("sg_1", "Beto")).unwrap();

        let tg_chats = telegram.load_chats_with_recent_messages().unwrap();
        assert_eq!(tg_chats.len(), 1);
        assert_eq!(tg_chats[0].id, "tg_1");
        assert_eq!(tg_chats[0].messages.len(), 1);
        assert_eq!(tg_chats[0].messages[0].text, "hola");

        let sg_chats = signal.load_chats_with_recent_messages().unwrap();
        assert_eq!(sg_chats.len(), 1);
        assert_eq!(sg_chats[0].id, "sg_1");

        // El texto no debe aparecer en claro en el archivo cifrado.
        let raw = fs::read(dir_tg.join("storage.sqlite")).unwrap();
        assert!(!raw.windows(4).any(|window| window == b"hola"));

        // Actualizar el mismo mensaje no duplica la fila.
        telegram
            .upsert_message(&ChatId::new("tg_1"), &message("10", "hola editado"))
            .unwrap();
        let history = telegram
            .load_chat_history(&ChatId::new("tg_1"), 100)
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, "hola editado");
        assert_eq!(history[0].reactions, vec![("👍".to_string(), 2)]);

        let _ = fs::remove_dir_all(dir_tg);
        let _ = fs::remove_dir_all(dir_sg);
    }

    #[test]
    fn guardar_la_ruta_del_medio_actualiza_solo_ese_mensaje() {
        let dir = temp_dir("media-path");
        let storage =
            Storage::open_with_key_path("telegram", &dir.join("storage.sqlite"), &[9u8; 32])
                .unwrap();
        let chat_id = ChatId::new("tg_1");
        storage.upsert_chat(&chat("tg_1", "Ana")).unwrap();
        storage
            .upsert_message(&chat_id, &message("10", "foto"))
            .unwrap();
        storage
            .upsert_message(&chat_id, &message("11", "texto"))
            .unwrap();

        storage
            .set_message_media_path(
                &chat_id,
                &MessageId::from("10"),
                std::path::Path::new("/tmp/tg_1_10.jpg"),
                MediaKind::Photo,
            )
            .unwrap();

        let history = storage.load_chat_history(&chat_id, 100).unwrap();
        let photo = history.iter().find(|m| m.id == "10").unwrap();
        assert_eq!(
            photo.image_path.as_deref(),
            Some(std::path::Path::new("/tmp/tg_1_10.jpg"))
        );
        assert_eq!(photo.media_kind, MediaKind::Photo);
        let text = history.iter().find(|m| m.id == "11").unwrap();
        assert!(text.image_path.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn una_clave_incorrecta_no_permite_leer() {
        let dir = temp_dir("wrong-key");
        let path = dir.join("storage.sqlite");

        {
            let storage = Storage::open_with_key_path("signal", &path, &[1u8; 32]).unwrap();
            storage.upsert_chat(&chat("sg_1", "Ana")).unwrap();
        }

        let error = match Storage::open_with_key_path("signal", &path, &[2u8; 32]) {
            Err(error) => error,
            Ok(_) => panic!("una clave distinta debe fallar"),
        };

        assert!(matches!(error, StorageError::WrongKey { .. }));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn el_historial_se_ordena_por_valor_numerico() {
        let dir = temp_dir("order");
        let storage =
            Storage::open_with_key_path("telegram", &dir.join("storage.sqlite"), &[3u8; 32])
                .unwrap();
        let chat_id = ChatId::new("tg_1");
        storage.upsert_chat(&chat("tg_1", "Ana")).unwrap();

        // Se insertan desordenados a propósito: "10" debe ir después de "9".
        for (id, text) in [("10", "diez"), ("9", "nueve")] {
            storage
                .upsert_message(&chat_id, &message(id, text))
                .unwrap();
        }

        let history = storage.load_chat_history(&chat_id, 100).unwrap();
        let ids: Vec<String> = history.iter().map(|m| m.id.to_string()).collect();
        assert_eq!(ids, vec!["9".to_string(), "10".to_string()]);

        let recent = storage.load_chats_with_recent_messages().unwrap();
        assert_eq!(recent[0].messages[0].text, "diez");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lectura_flags_borrado_y_aliases_se_persisten() {
        let dir = temp_dir("crud");
        let storage =
            Storage::open_with_key_path("signal", &dir.join("storage.sqlite"), &[4u8; 32]).unwrap();
        let chat_id = ChatId::new("sg_1");
        storage.upsert_chat(&chat("sg_1", "Ana")).unwrap();
        storage
            .upsert_message(&chat_id, &message("9", "uno"))
            .unwrap();
        storage
            .upsert_message(&chat_id, &message("10", "dos"))
            .unwrap();

        storage
            .update_read_state(&chat_id, 2, 9, 0, Some(9))
            .unwrap();
        let loaded = storage.load_chats().unwrap();
        assert_eq!(loaded[0].unread_count, 2);
        assert_eq!(loaded[0].read_inbox_max_id, 9);
        assert_eq!(loaded[0].unread_divider_max_id, Some(9));

        storage
            .set_chat_flags(&chat_id, true, false, true, true)
            .unwrap();
        let loaded = storage.load_chats().unwrap();
        assert!(
            loaded[0].archived
                && !loaded[0].muted
                && loaded[0].dismissed
                && loaded[0].forced_unread
        );

        storage.upsert_alias("sg_+123", "sg_aci-ana").unwrap();
        let aliases = storage.load_aliases().unwrap();
        assert_eq!(
            aliases.get("sg_+123").map(String::as_str),
            Some("sg_aci-ana")
        );

        storage
            .delete_message(&chat_id, &MessageId::from("9"))
            .unwrap();
        assert_eq!(storage.load_chat_history(&chat_id, 100).unwrap().len(), 1);

        storage.clear_chat(&chat_id).unwrap();
        assert!(storage.load_chat_history(&chat_id, 100).unwrap().is_empty());

        storage.delete_chat(&chat_id).unwrap();
        assert!(storage.load_chats().unwrap().is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn el_estado_opaco_se_guarda_y_se_borra() {
        let dir = temp_dir("state");
        let storage =
            Storage::open_with_key_path("telegram", &dir.join("storage.sqlite"), &[6u8; 32])
                .unwrap();

        assert_eq!(storage.get_state("telegram.session").unwrap(), None);
        storage
            .put_state("telegram.session", b"bytes-de-sesion")
            .unwrap();
        assert_eq!(
            storage.get_state("telegram.session").unwrap().as_deref(),
            Some(b"bytes-de-sesion".as_slice())
        );

        // Sobrescribir no duplica la fila.
        storage.put_state("telegram.session", b"nueva").unwrap();
        assert_eq!(
            storage.get_state("telegram.session").unwrap().as_deref(),
            Some(b"nueva".as_slice())
        );

        storage.delete_state("telegram.session").unwrap();
        assert_eq!(storage.get_state("telegram.session").unwrap(), None);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "diagnóstico local del almacén real de Signal"]
    fn diagnostico_almacen_signal_real() {
        let dir = PersistedConfig::service_data_dir("signal");
        let key = key::resolve_key("signal", &dir).expect("clave del almacén");
        let path = dir.join("storage.sqlite");
        let conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("abrir en solo lectura");
        conn.key(None::<&str>, key.as_slice(), false)
            .expect("aplicar clave");

        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap_or(0) };
        let chats = count("SELECT count(*) FROM chats");
        let messages = count("SELECT count(*) FROM messages");
        let empty = count(
            "SELECT count(*) FROM chats c WHERE NOT EXISTS (SELECT 1 FROM messages m WHERE m.chat_id = c.id)",
        );
        let aliases = count("SELECT count(*) FROM identity_aliases");
        let duplicates = count(
            "SELECT count(*) FROM identity_aliases a
             JOIN chats f ON f.id = a.alias_chat_id
             JOIN chats t ON t.id = a.canonical_chat_id",
        );
        let orphans = count(
            "SELECT count(*) FROM identity_aliases a
             JOIN chats f ON f.id = a.alias_chat_id
             WHERE NOT EXISTS (SELECT 1 FROM chats t WHERE t.id = a.canonical_chat_id)",
        );

        let has_pinned =
            count("SELECT count(*) FROM pragma_table_info('chats') WHERE name = 'pinned'");
        let pinned = count("SELECT count(*) FROM chats WHERE pinned = 1");
        let con_mensajes =
            count("SELECT count(*) FROM (SELECT chat_id FROM messages GROUP BY chat_id)");
        let grupos = count(
            "SELECT count(*) FROM (SELECT chat_id FROM messages WHERE chat_id LIKE 'sg_group:%' GROUP BY chat_id)",
        );
        let top = |n: i64| -> i64 {
            conn.query_row(
                "SELECT c FROM (SELECT count(*) c FROM messages GROUP BY chat_id ORDER BY c DESC) LIMIT 1 OFFSET ?1",
                [n],
                |row| row.get(0),
            )
            .unwrap_or(0)
        };
        println!(
            "chats={chats} mensajes={messages} vacios={empty} aliases={aliases} duplicados={duplicates} alias_huerfano={orphans} col_pinned={has_pinned} fijados={pinned} chats_con_mensajes={con_mensajes} de_grupo={grupos} top=[{},{},{}]",
            top(0),
            top(1),
            top(2)
        );
    }

    #[test]
    fn pinned_message_y_ttl_se_persisten_y_el_efimero_se_marca_consumido() {
        let dir = temp_dir("ttl");
        let path = dir.join("storage.sqlite");
        let storage = Storage::open_with_key_path("telegram", &path, &[9u8; 32]).unwrap();
        let mut chat = chat("tg_7", "Ana");
        chat.pinned = true;
        storage.upsert_chat(&chat).unwrap();
        let pinned = MessageId::from("15");
        storage.set_pinned_message(&chat.id, Some(&pinned)).unwrap();

        let mut efimero = message("15", "foto");
        efimero.ttl_seconds = Some(30);
        efimero.media_size = Some(1024);
        efimero.media_name = Some("foto.jpg".to_string());
        storage.store_message(&chat.id, &efimero).unwrap();

        let recargado = storage.load_chats().unwrap();
        assert_eq!(recargado[0].pinned_msg_id.as_ref(), Some(&pinned));
        let historial = storage.load_chat_history(&chat.id, 10).unwrap();
        assert_eq!(historial[0].ttl_seconds, Some(30));
        assert_eq!(historial[0].media_size, Some(1024));
        assert_eq!(historial[0].media_name.as_deref(), Some("foto.jpg"));

        storage.mark_ephemeral_consumed(&chat.id, &pinned).unwrap();
        let historial = storage.load_chat_history(&chat.id, 10).unwrap();
        assert!(historial[0].ephemeral_consumed);
        assert!(historial[0].image_path.is_none());

        drop(storage);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn los_archivos_de_sqlite_quedan_privados() {
        let dir = temp_dir("perms");
        let path = dir.join("storage.sqlite");
        let storage = Storage::open_with_key_path("telegram", &path, &[8u8; 32]).unwrap();
        storage.upsert_chat(&chat("tg_1", "Ana")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for candidate in storage_sidecars(&path) {
                if candidate.exists() {
                    let mode = fs::metadata(&candidate).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "{} debe ser 0600", candidate.display());
                }
            }
        }

        drop(storage);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn borrar_el_almacen_elimina_sus_archivos_sin_tocar_otros() {
        let dir = temp_dir("wipe");
        let storage =
            Storage::open_with_key_path("signal", &dir.join("storage.sqlite"), &[5u8; 32]).unwrap();
        storage.upsert_chat(&chat("sg_1", "Ana")).unwrap();
        fs::write(dir.join(".storage.key"), "x").unwrap();
        fs::write(dir.join("signal-cli-data"), "ajeno").unwrap();
        drop(storage);

        wipe_dir(&dir).unwrap();

        assert!(!dir.join("storage.sqlite").exists());
        assert!(!dir.join(".storage.key").exists());
        assert!(dir.join("signal-cli-data").exists());

        let _ = fs::remove_dir_all(dir);
    }
}
