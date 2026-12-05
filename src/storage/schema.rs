//! Esquema SQL común a todos los almacenes por servicio.
//!
//! Cada servicio abre su propia base de datos cifrada, así que estas tablas no llevan
//! una columna de servicio: el aislamiento se garantiza por archivo.

pub(crate) const SCHEMA_VERSION: i32 = 5;

pub(crate) const CREATE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS chats (
    id                    TEXT PRIMARY KEY,
    contact_name          TEXT NOT NULL,
    service_name          TEXT NOT NULL,
    service_badge         TEXT NOT NULL,
    service_css_class     TEXT NOT NULL,
    avatar_color_class    TEXT NOT NULL,
    avatar_path           TEXT,
    category              TEXT NOT NULL,
    unread_count          INTEGER NOT NULL DEFAULT 0,
    read_inbox_max_id     INTEGER NOT NULL DEFAULT 0,
    read_outbox_max_id    INTEGER NOT NULL DEFAULT 0,
    unread_divider_max_id INTEGER,
    forced_unread         INTEGER NOT NULL DEFAULT 0,
    dismissed             INTEGER NOT NULL DEFAULT 0,
    history_loaded        INTEGER NOT NULL DEFAULT 1,
    archived              INTEGER NOT NULL DEFAULT 0,
    muted                 INTEGER NOT NULL DEFAULT 0,
    mute_until            INTEGER,
    folder_id             INTEGER,
    pinned                INTEGER NOT NULL DEFAULT 0,
    pinned_msg_id         TEXT,
    updated_at            INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS messages (
    chat_id           TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    msg_id            TEXT NOT NULL,
    sender            TEXT NOT NULL,
    text              TEXT NOT NULL,
    markup_text       TEXT NOT NULL,
    preview_text      TEXT NOT NULL,
    time_label        TEXT NOT NULL,
    outgoing          INTEGER NOT NULL,
    edited            INTEGER NOT NULL,
    reply_to_id       TEXT,
    reply_to_preview  TEXT,
    media_path        TEXT,
    media_kind        TEXT NOT NULL,
    is_sticker        INTEGER NOT NULL DEFAULT 0,
    grouped_id        INTEGER,
    views             INTEGER,
    reactions_json    TEXT NOT NULL DEFAULT '[]',
    my_reaction       TEXT,
    author_id         TEXT,
    ttl_seconds       INTEGER,
    media_size        INTEGER,
    media_name        TEXT,
    ephemeral_consumed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (chat_id, msg_id)
);

CREATE INDEX IF NOT EXISTS idx_messages_chat ON messages(chat_id);

CREATE TABLE IF NOT EXISTS identity_aliases (
    alias_chat_id     TEXT PRIMARY KEY,
    canonical_chat_id TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS app_state (
    key        TEXT PRIMARY KEY,
    value      BLOB NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0
);
"#;
