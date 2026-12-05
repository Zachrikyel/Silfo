//! Motor de Signal sobre `signal-cli` (dispositivo vinculado, JSON-RPC por stdio).
//!
//! `signal-cli` corre como proceso auxiliar gestionado por [`Sidecar`]. Silfo nunca
//! habla con los servidores de Signal: solo envía comandos JSON-RPC y recibe eventos.
//! La cuenta se vincula escaneando un QR con la app oficial, igual que Telegram, sin
//! pedir número, SMS ni credenciales de API en la interfaz.
//!
//! Actualizar Signal consiste en sustituir el binario en disco y reiniciar Silfo.

use crate::backends::sidecar::{Sidecar, SidecarClient};
use crate::backends::signal_import;
use crate::backends::{Backend, BackendDescriptor, BackendKind};
use crate::config::PersistedConfig;
use crate::model::{ChatCategory, ChatId, ChatSession, MediaKind, MessageId, MockMessage};
use crate::storage::Storage;
use crate::telegram_auth::render_qr_svg;
use crate::util::{
    compute_initials, escape_and_autolink_segment, is_renderable_image_file, media_kind_from_path,
    pick_avatar_color_class, single_line_preview,
};
use fs2::FileExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc as tokio_mpsc;

/// Versión del binario que Silfo descarga bajo demanda. No se empaqueta en el repo:
/// el usuario puede reemplazarlo por otra versión sin recompilar.
const SIGNAL_CLI_VERSION: &str = "0.14.10";
const SIGNAL_CLI_URL: &str = "https://github.com/AsamK/signal-cli/releases/download/v0.14.10/signal-cli-0.14.10-Linux-native.tar.gz";
/// SHA-256 del paquete native oficial de la versión fijada.
const SIGNAL_CLI_SHA256: &str = "db9297789c5bbc6131df505d2f37abe43efa0b54200585f5e56b478e1cd93916";
/// Nombre con el que Signal mostrará este dispositivo vinculado.
const DEVICE_NAME: &str = "Silfo";
/// Los URI de vinculación de Signal caducan pronto; el botón «Generar nuevo código»
/// vuelve a pedir uno. No se promete una duración exacta al usuario.
const LINK_VALID_FOR: u64 = 120;
/// Mensajes recientes que se reconstruyen al abrir un chat. Evita bloquear GTK
/// con conversaciones de miles de mensajes; el resto se cargará por páginas.
const HISTORY_LIMIT: usize = 120;

#[derive(Clone)]
pub(crate) enum SignalCommand {
    /// Comprueba si hay una cuenta vinculada y carga sus chats.
    ConnectAndCheck,
    /// Pide un `deviceLinkUri` y muestra el QR.
    StartLink,
    /// Descarta el QR y el `finishLink` pendientes.
    CancelLink,
    /// Borra los datos locales de Signal (nunca borra la cuenta del servidor).
    Logout,
    SendMessage {
        chat_id: ChatId,
        text: String,
        reply_to_msg_id: Option<MessageId>,
        reply_to_author: Option<String>,
    },
    SendAttachment {
        chat_id: ChatId,
        path: PathBuf,
        caption: String,
    },
    SendReaction {
        chat_id: ChatId,
        msg_id: MessageId,
        author: Option<String>,
        emoji: String,
        remove: bool,
    },
    DeleteMessage {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    MarkRead {
        chat_id: ChatId,
    },
    PinChat {
        chat_id: ChatId,
        pinned: bool,
    },
    LoadHistory {
        chat_id: ChatId,
        limit: usize,
    },
    LoadOlderHistory {
        chat_id: ChatId,
        before_id: MessageId,
        limit: usize,
    },
    ImportDesktop,
}

#[allow(clippy::large_enum_variant)] // Los eventos llevan Vec de chats/mensajes.
#[derive(Clone)]
pub(crate) enum SignalEvent {
    /// No hay cuenta vinculada (o falta el binario). La UI vuelve a «Sin sesión».
    NotLinked,
    Connected {
        status_text: String,
    },
    /// Error transitorio: no borra la cuenta recordada.
    Disconnected {
        status_text: String,
    },
    QrReady {
        url: String,
        svg: String,
        valid_for: u64,
    },
    QrCancelled,
    AuthError(String),
    ChatsLoaded(Vec<ChatSession>),
    IncomingMessage {
        chat_id: ChatId,
        contact_name: String,
        message: MockMessage,
    },
    HistoryLoaded {
        chat_id: ChatId,
        messages: Vec<MockMessage>,
    },
    OlderHistoryLoaded {
        chat_id: ChatId,
        messages: Vec<MockMessage>,
    },
    ReactionReceived {
        chat_id: ChatId,
        msg_id: MessageId,
        emoji: String,
        remove: bool,
    },
    MessageDeleted {
        chat_id: ChatId,
        msg_id: MessageId,
    },
    ImportFinished {
        chats: usize,
        messages: usize,
    },
    /// Fallo de una operación concreta (enviar, guardar metadatos) sin tumbar la sesión.
    OperationError(String),
}

pub(crate) fn spawn_signal_runtime(
    event_tx: std_mpsc::Sender<SignalEvent>,
) -> tokio_mpsc::UnboundedSender<SignalCommand> {
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<SignalCommand>();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("No se pudo iniciar el runtime tokio para Signal");

        rt.block_on(run_signal_worker(cmd_rx, event_tx));
    });

    cmd_tx
}

enum Internal {
    LinkFinished {
        generation: u64,
        result: Result<LinkedAccount, String>,
    },
    /// El proceso sidecar (`signal-cli`) terminó. La generación evita actuar sobre
    /// un cierre que el propio worker provocó al reiniciar o cerrar sesión.
    SidecarClosed { generation: u64 },
    /// Reintento programado tras un fallo o caída del sidecar.
    RetryConnect { generation: u64 },
}

/// Espera entre reintentos del sidecar: 1, 2, 4, 8, 16 y como máximo 30 segundos.
fn reconnect_backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(5)).min(30))
}

struct LinkedAccount {
    aci: String,
    number: Option<String>,
}

struct Worker {
    event_tx: std_mpsc::Sender<SignalEvent>,
    internal_tx: tokio_mpsc::UnboundedSender<Internal>,
    notify_tx: tokio_mpsc::UnboundedSender<Value>,
    sidecar: Option<SidecarClient>,
    sidecar_generation: u64,
    reconnect_generation: u64,
    reconnect_attempt: u32,
    account: Option<String>,
    number: Option<String>,
    link_generation: u64,
    link_pending: bool,
    chat_names: HashMap<ChatId, String>,
    /// Alias `sg_<número>` → `sg_<ACI>`. Signal puede omitir `sourceNumber` en
    /// sobres con remitente sellado; sin este mapa el mensaje abriría un chat
    /// duplicado con el ACI como identificador.
    chat_aliases: HashMap<String, String>,
    /// `flock` sobre el directorio de datos: dos instancias no deben compartir la DB.
    lock: Option<File>,
    /// Almacén cifrado propio de Silfo. Si no se puede abrir, Signal funciona en memoria.
    storage: Option<Storage>,
}

impl Worker {
    fn new(
        event_tx: std_mpsc::Sender<SignalEvent>,
        internal_tx: tokio_mpsc::UnboundedSender<Internal>,
        notify_tx: tokio_mpsc::UnboundedSender<Value>,
    ) -> Self {
        Self {
            event_tx,
            internal_tx,
            notify_tx,
            sidecar: None,
            sidecar_generation: 0,
            reconnect_generation: 0,
            reconnect_attempt: 0,
            account: None,
            number: None,
            link_generation: 0,
            link_pending: false,
            chat_names: HashMap::new(),
            chat_aliases: HashMap::new(),
            lock: None,
            storage: None,
        }
    }

    fn emit(&self, event: SignalEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Programa un reintento automático con backoff cuando el sidecar se cae o falla
    /// temporalmente y sigue habiendo una cuenta vinculada.
    fn schedule_reconnect(&mut self, reason: &str) {
        self.reconnect_generation = self.reconnect_generation.wrapping_add(1);
        let generation = self.reconnect_generation;
        let delay = reconnect_backoff(self.reconnect_attempt);
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        self.emit(SignalEvent::Disconnected {
            status_text: format!("{reason} Reintentando en {} s…", delay.as_secs()),
        });
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = internal_tx.send(Internal::RetryConnect { generation });
        });
    }

    async fn handle_command(&mut self, command: SignalCommand) {
        match command {
            SignalCommand::ConnectAndCheck => self.connect_and_check().await,
            SignalCommand::StartLink => self.start_link().await,
            SignalCommand::CancelLink => self.cancel_link().await,
            SignalCommand::Logout => self.logout().await,
            SignalCommand::SendMessage {
                chat_id,
                text,
                reply_to_msg_id,
                reply_to_author,
            } => {
                self.send_message(chat_id, text, reply_to_msg_id, reply_to_author)
                    .await
            }
            SignalCommand::SendAttachment {
                chat_id,
                path,
                caption,
            } => self.send_attachment(chat_id, path, caption).await,
            SignalCommand::SendReaction {
                chat_id,
                msg_id,
                author,
                emoji,
                remove,
            } => {
                self.send_reaction(chat_id, msg_id, author, emoji, remove)
                    .await
            }
            SignalCommand::DeleteMessage { chat_id, msg_id } => {
                self.delete_message(chat_id, msg_id).await
            }
            SignalCommand::MarkRead { chat_id } => self.mark_read(chat_id),
            SignalCommand::PinChat { chat_id, pinned } => self.pin_chat(chat_id, pinned),
            SignalCommand::LoadHistory { chat_id, limit } => self.load_history(chat_id, limit),
            SignalCommand::LoadOlderHistory {
                chat_id,
                before_id,
                limit,
            } => self.load_older_history(chat_id, before_id, limit),
            SignalCommand::ImportDesktop => self.import_desktop().await,
        }
    }

    async fn handle_internal(&mut self, internal: Internal) {
        match internal {
            Internal::LinkFinished { generation, result } => {
                if generation != self.link_generation {
                    return;
                }
                self.link_pending = false;
                match result {
                    Ok(account) => {
                        self.reconnect_attempt = 0;
                        self.reconnect_generation = self.reconnect_generation.wrapping_add(1);
                        self.account = Some(account.aci);
                        self.number = account.number;
                        self.emit(SignalEvent::Connected {
                            status_text: "Conectado a Signal · Cargando chats...".to_string(),
                        });
                        if let Some(client) = self.sidecar.clone() {
                            self.load_chats(&client).await;
                        }
                    }
                    Err(error) if error.contains("no respondió") => {
                        self.emit(SignalEvent::QrCancelled);
                        self.emit(SignalEvent::Disconnected {
                            status_text: "El código caducó. Genera uno nuevo.".to_string(),
                        });
                    }
                    Err(error) => self.emit(SignalEvent::AuthError(error)),
                }
            }
            Internal::SidecarClosed { generation } => {
                if generation != self.sidecar_generation {
                    return;
                }
                self.sidecar = None;
                if self.account.is_some() && !self.link_pending {
                    self.schedule_reconnect("El proceso de Signal se detuvo.");
                }
            }
            Internal::RetryConnect { generation } => {
                if generation != self.reconnect_generation
                    || self.link_pending
                    || self.account.is_none()
                {
                    return;
                }
                self.connect_and_check().await;
            }
        }
    }

    async fn connect_and_check(&mut self) {
        let Some((aci, number)) = read_saved_account() else {
            self.emit(SignalEvent::NotLinked);
            return;
        };
        self.account = Some(aci.clone());
        self.number = number;
        self.load_stored();

        // No descargar 113 MB en segundo plano al abrir la app. Si falta el binario,
        // el usuario lo pedirá explícitamente con «Iniciar sesión».
        if resolve_binary().is_none() {
            self.emit(SignalEvent::Disconnected {
                status_text:
                    "Signal no está instalado todavía. Pulsa «Iniciar sesión» para descargarlo."
                        .to_string(),
            });
            return;
        }

        let client = match self.ensure_sidecar().await {
            Ok(client) => client,
            Err(error) => {
                if error.contains("Otra instancia de Silfo") {
                    self.emit(SignalEvent::Disconnected {
                        status_text: format!("Signal: {error}"),
                    });
                } else {
                    self.schedule_reconnect(&format!("Signal: {error}."));
                }
                return;
            }
        };

        match client
            .request("listAccounts", None, Duration::from_secs(20))
            .await
        {
            Ok(value) => {
                let accounts = value.as_array().cloned().unwrap_or_default();
                if accounts.is_empty() {
                    self.account = None;
                    self.number = None;
                    clear_saved_account();
                    self.restart_sidecar().await;
                    self.emit(SignalEvent::NotLinked);
                    return;
                }

                let chosen = accounts
                    .iter()
                    .find(|account| account_matches(account, &aci))
                    .or_else(|| accounts.first())
                    .cloned()
                    .unwrap_or(Value::Null);
                let chosen_aci = chosen
                    .get("aci")
                    .and_then(Value::as_str)
                    .or_else(|| chosen.get("uuid").and_then(Value::as_str))
                    .unwrap_or(&aci)
                    .to_string();
                let chosen_number = chosen
                    .get("number")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.account = Some(chosen_aci.clone());
                self.number = chosen_number.clone();
                self.reconnect_attempt = 0;
                if let Err(error) = write_saved_account(&chosen_aci, chosen_number.as_deref()) {
                    self.emit(SignalEvent::OperationError(error));
                }

                self.emit(SignalEvent::Connected {
                    status_text: "Conectado a Signal · Sincronizando chats...".to_string(),
                });
                self.load_chats(&client).await;
            }
            Err(error) => {
                self.restart_sidecar().await;
                self.schedule_reconnect(&format!("Signal: {error}."));
            }
        }
    }

    async fn start_link(&mut self) {
        self.reconnect_generation = self.reconnect_generation.wrapping_add(1);
        self.reconnect_attempt = 0;
        self.link_generation = self.link_generation.wrapping_add(1);
        let generation = self.link_generation;
        self.link_pending = true;

        // Un `finishLink` anterior puede seguir esperando al móvil. Reiniciar el
        // sidecar lo cancela de verdad y evita dos vinculaciones simultáneas.
        self.restart_sidecar().await;

        let client = match self.ensure_sidecar().await {
            Ok(client) => client,
            Err(error) => {
                self.link_pending = false;
                self.emit(SignalEvent::AuthError(error));
                return;
            }
        };

        match client
            .request("startLink", None, Duration::from_secs(20))
            .await
        {
            Ok(value) => {
                let uri = value
                    .get("deviceLinkUri")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if uri.is_empty() {
                    self.link_pending = false;
                    self.emit(SignalEvent::AuthError(
                        "Signal no devolvió una URI de vinculación.".to_string(),
                    ));
                    return;
                }

                match render_qr_svg(&uri) {
                    Ok(svg) => self.emit(SignalEvent::QrReady {
                        url: uri.clone(),
                        svg,
                        valid_for: LINK_VALID_FOR,
                    }),
                    Err(error) => {
                        self.link_pending = false;
                        self.emit(SignalEvent::AuthError(error));
                        return;
                    }
                }

                let finish_client = client.clone();
                let internal_tx = self.internal_tx.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let params = json!({
                        "deviceLinkUri": uri,
                        "deviceName": DEVICE_NAME,
                    });
                    let result = match finish_client
                        .request("finishLink", Some(params), Duration::from_secs(300))
                        .await
                    {
                        Ok(value) => {
                            let aci = value
                                .get("aci")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let number = value
                                .get("number")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if aci.is_empty() {
                                Err("Signal no devolvió el ACI de la cuenta vinculada.".to_string())
                            } else {
                                if let Err(error) = write_saved_account(&aci, number.as_deref()) {
                                    let _ = event_tx.send(SignalEvent::OperationError(error));
                                }
                                Ok(LinkedAccount { aci, number })
                            }
                        }
                        Err(error) => Err(error),
                    };
                    let _ = internal_tx.send(Internal::LinkFinished { generation, result });
                });
            }
            Err(error) => {
                self.link_pending = false;
                self.emit(SignalEvent::AuthError(error));
            }
        }
    }

    async fn cancel_link(&mut self) {
        self.link_generation = self.link_generation.wrapping_add(1);
        self.link_pending = false;
        self.restart_sidecar().await;
        self.emit(SignalEvent::QrCancelled);
        if self.account.is_some() {
            // Había una sesión previa antes de abrir el QR: reanudarla.
            self.connect_and_check().await;
        } else {
            self.emit(SignalEvent::Disconnected {
                status_text: "Vinculación de Signal cancelada.".to_string(),
            });
        }
    }

    async fn logout(&mut self) {
        self.reconnect_generation = self.reconnect_generation.wrapping_add(1);
        self.reconnect_attempt = 0;
        self.link_generation = self.link_generation.wrapping_add(1);
        self.link_pending = false;
        self.restart_sidecar().await;
        self.account = None;
        self.number = None;
        self.chat_names.clear();
        self.chat_aliases.clear();
        self.lock = None;
        self.storage = None;
        clear_saved_account();
        let _ = crate::storage::wipe_service_storage("signal");

        // Borrar solo los datos locales. `deleteAccount` borraría la cuenta real.
        let dir = PersistedConfig::signal_data_dir();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let _ = tokio::fs::create_dir_all(&dir).await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).await;
        }

        self.emit(SignalEvent::NotLinked);
    }

    async fn load_chats(&mut self, client: &SidecarClient) {
        let Some(account) = self.account.clone() else {
            return;
        };
        let params = Some(json!({ "account": account }));

        let contacts = client
            .request("listContacts", params.clone(), Duration::from_secs(25))
            .await
            .unwrap_or_else(|_| Value::Array(Vec::new()));
        let groups = client
            .request("listGroups", params, Duration::from_secs(25))
            .await
            .unwrap_or_else(|_| Value::Array(Vec::new()));

        self.chat_aliases = build_chat_aliases(&contacts);
        let mut chats = build_chats(&contacts, &groups, &account, self.number.as_deref());
        for chat in &mut chats {
            chat.history_loaded = false;
            self.chat_names
                .insert(chat.id.clone(), chat.contact_name.clone());
        }
        if let Some(storage) = &self.storage {
            for chat in &chats {
                let _ = storage.ensure_chat_metadata(chat);
            }
            for (alias, canonical) in &self.chat_aliases {
                let _ = storage.upsert_alias(alias, canonical);
            }
        }
        self.emit(SignalEvent::ChatsLoaded(chats));
    }

    /// Base común de `send`: resuelve cuenta y destinatario (directo o grupo).
    fn send_params(&self, chat_id: &ChatId, account: &str, message: &str) -> Option<Value> {
        let target = chat_id.strip_prefix("sg_")?;
        let mut params = json!({ "account": account, "message": message });
        if let Some(group_id) = target.strip_prefix("group:") {
            params["groupId"] = json!(group_id);
        } else {
            params["recipient"] = json!([target]);
        }
        Some(params)
    }

    fn target_params(&self, chat_id: &ChatId, account: &str) -> Option<Value> {
        self.send_params(chat_id, account, "")
    }

    fn own_identity(&self) -> Option<String> {
        self.number.clone().or_else(|| self.account.clone())
    }

    fn ensure_stored_chat(&mut self, chat_id: &ChatId) {
        let Some(storage) = &self.storage else {
            return;
        };
        let name = self
            .chat_names
            .get(chat_id)
            .cloned()
            .unwrap_or_else(|| chat_id.to_string());
        let category = if chat_id.as_str().contains("sg_group:") {
            ChatCategory::GroupOrChannel
        } else {
            ChatCategory::Direct
        };
        let session = chat_session(chat_id.clone(), name, category);
        let _ = storage.ensure_chat_metadata(&session);
    }

    fn persist_message(&mut self, chat_id: &ChatId, message: &MockMessage) {
        self.ensure_stored_chat(chat_id);
        if let Some(storage) = &self.storage {
            let _ = storage.store_message(chat_id, message);
        }
    }

    /// Carga los chats, el historial reciente y los alias guardados en SQLCipher.
    /// Se emite antes de contactar con `signal-cli`, para que la UI no arranque vacía.
    fn apply_stored_reaction(
        &mut self,
        chat_id: &ChatId,
        message_id: &MessageId,
        emoji: &str,
        remove: bool,
    ) {
        let Some(storage) = &self.storage else {
            return;
        };
        let Ok(Some(mut message)) = storage.get_message(chat_id, message_id) else {
            return;
        };
        if remove {
            if let Some(index) = message
                .reactions
                .iter()
                .position(|(value, _)| value == emoji)
            {
                if message.reactions[index].1 > 1 {
                    message.reactions[index].1 -= 1;
                } else {
                    message.reactions.remove(index);
                }
            }
        } else if let Some((_, count)) = message
            .reactions
            .iter_mut()
            .find(|(value, _)| value == emoji)
        {
            *count += 1;
        } else {
            message.reactions.push((emoji.to_string(), 1));
        }
        let _ = storage.upsert_message(chat_id, &message);
    }

    fn load_stored(&mut self) {
        let Some(storage) = &self.storage else {
            return;
        };
        if !self.chat_names.is_empty() {
            return;
        }

        if let Ok(aliases) = storage.load_aliases() {
            for (alias, canonical) in aliases {
                self.chat_aliases.insert(alias, canonical);
            }
        }

        if let Ok(mut chats) = storage.load_chats_with_recent_messages() {
            if chats.is_empty() {
                return;
            }
            for chat in &mut chats {
                chat.history_loaded = false;
                self.chat_names
                    .insert(chat.id.clone(), chat.contact_name.clone());
            }
            self.emit(SignalEvent::ChatsLoaded(chats));
        }
    }

    async fn send_message(
        &mut self,
        chat_id: ChatId,
        text: String,
        reply_to_msg_id: Option<MessageId>,
        reply_to_author: Option<String>,
    ) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let Some(account) = self.account.clone() else {
            self.emit(SignalEvent::OperationError(
                "Signal no está vinculado.".to_string(),
            ));
            return;
        };
        let Some(client) = self.sidecar.clone() else {
            self.emit(SignalEvent::OperationError(
                "Signal no está conectado.".to_string(),
            ));
            return;
        };
        let Some(mut params) = self.send_params(&chat_id, &account, &text) else {
            return;
        };

        // `signal-cli` exige autor y timestamp para una cita; sin autor se envía
        // el texto sin cita en lugar de provocar un error del servidor.
        if let (Some(quote_id), Some(author)) = (reply_to_msg_id, reply_to_author) {
            params["quoteTimestamp"] = json!(quote_id.as_i64());
            params["quoteAuthor"] = json!(author);
        }

        match client
            .request("send", Some(params), Duration::from_secs(45))
            .await
        {
            Ok(value) => {
                let timestamp = value
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(now_millis);
                let message_id = MessageId::from_timestamp(timestamp);
                let name = self
                    .chat_names
                    .get(&chat_id)
                    .cloned()
                    .unwrap_or_else(|| chat_id.to_string());
                let message = MockMessage {
                    id: message_id,
                    author_id: self.own_identity(),
                    sender: "Tú".to_string(),
                    markup_text: escape_and_autolink_segment(&text),
                    preview_text: text.clone(),
                    text,
                    time: format_signal_timestamp(timestamp),
                    outgoing: true,
                    edited: false,
                    reply_to_id: None,
                    reply_to_preview: None,
                    image_path: None,
                    media_kind: MediaKind::None,
                    media_state: crate::model::MediaDownloadState::NotStarted,
                    is_sticker: false,
                    grouped_id: None,
                    views: None,
                    reactions: Vec::new(),
                    my_reaction: None,
                    ttl_seconds: None,
                    media_size: None,
                    media_name: None,
                    ephemeral_consumed: false,
                };
                self.persist_message(&chat_id, &message);
                self.emit(SignalEvent::IncomingMessage {
                    chat_id,
                    contact_name: name,
                    message,
                });
            }
            Err(error) => self.emit(SignalEvent::OperationError(format!(
                "No se pudo enviar por Signal: {error}"
            ))),
        }
    }

    async fn send_attachment(&mut self, chat_id: ChatId, path: PathBuf, caption: String) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let Some(account) = self.account.clone() else {
            self.emit(SignalEvent::OperationError(
                "Signal no está vinculado.".to_string(),
            ));
            return;
        };
        let Some(client) = self.sidecar.clone() else {
            self.emit(SignalEvent::OperationError(
                "Signal no está conectado.".to_string(),
            ));
            return;
        };

        // Copia propia del adjunto para que el historial no dependa del archivo original.
        let media_dir = PersistedConfig::service_cache_dir("signal").join("media");
        let _ = tokio::fs::create_dir_all(&media_dir).await;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "adjunto".to_string());
        let stored_path = media_dir.join(format!("{}-{}", now_millis(), file_name));
        if tokio::fs::copy(&path, &stored_path).await.is_err() {
            self.emit(SignalEvent::OperationError(
                "No se pudo preparar el adjunto para Signal.".to_string(),
            ));
            return;
        }

        let media_kind = media_kind_from_path(&stored_path);
        let mut params = match self.send_params(&chat_id, &account, &caption) {
            Some(params) => params,
            None => return,
        };
        params["attachments"] = json!([stored_path.to_string_lossy()]);

        match client
            .request("send", Some(params), Duration::from_secs(120))
            .await
        {
            Ok(value) => {
                let timestamp = value
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(now_millis);
                let name = self
                    .chat_names
                    .get(&chat_id)
                    .cloned()
                    .unwrap_or_else(|| chat_id.to_string());
                let preview_text = if caption.is_empty() {
                    format!("📎 {file_name}")
                } else {
                    single_line_preview(&caption)
                };
                let message = MockMessage {
                    id: MessageId::from_timestamp(timestamp),
                    author_id: self.own_identity(),
                    sender: "Tú".to_string(),
                    markup_text: if caption.is_empty() {
                        String::new()
                    } else {
                        escape_and_autolink_segment(&caption)
                    },
                    preview_text,
                    text: caption,
                    time: format_signal_timestamp(timestamp),
                    outgoing: true,
                    edited: false,
                    reply_to_id: None,
                    reply_to_preview: None,
                    image_path: Some(stored_path),
                    media_kind,
                    media_state: crate::model::MediaDownloadState::Ready,
                    is_sticker: media_kind == MediaKind::Sticker,
                    grouped_id: None,
                    views: None,
                    reactions: Vec::new(),
                    my_reaction: None,
                    ttl_seconds: None,
                    media_size: None,
                    media_name: None,
                    ephemeral_consumed: false,
                };
                self.persist_message(&chat_id, &message);
                self.emit(SignalEvent::IncomingMessage {
                    chat_id,
                    contact_name: name,
                    message,
                });
            }
            Err(error) => self.emit(SignalEvent::OperationError(format!(
                "No se pudo enviar el adjunto por Signal: {error}"
            ))),
        }
    }

    async fn send_reaction(
        &mut self,
        chat_id: ChatId,
        msg_id: MessageId,
        author: Option<String>,
        emoji: String,
        remove: bool,
    ) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let (Some(account), Some(client)) = (self.account.clone(), self.sidecar.clone()) else {
            return;
        };
        let Some(mut params) = self.target_params(&chat_id, &account) else {
            return;
        };
        params["emoji"] = json!(emoji);
        params["targetTimestamp"] = json!(msg_id.as_i64());
        if let Some(author) = author {
            params["targetAuthor"] = json!(author);
        }
        if remove {
            params["remove"] = json!(true);
        }

        if let Err(error) = client
            .request("sendReaction", Some(params), Duration::from_secs(20))
            .await
        {
            self.emit(SignalEvent::OperationError(format!(
                "No se pudo reaccionar en Signal: {error}"
            )));
        }
    }

    async fn delete_message(&mut self, chat_id: ChatId, msg_id: MessageId) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let (Some(account), Some(client)) = (self.account.clone(), self.sidecar.clone()) else {
            return;
        };
        let Some(mut params) = self.target_params(&chat_id, &account) else {
            return;
        };
        params["targetTimestamp"] = json!(msg_id.as_i64());

        match client
            .request("remoteDelete", Some(params), Duration::from_secs(20))
            .await
        {
            Ok(_) => {
                if let Some(storage) = &self.storage {
                    let _ = storage.delete_message(&chat_id, &msg_id);
                }
            }
            Err(error) => self.emit(SignalEvent::OperationError(format!(
                "No se pudo borrar el mensaje en Signal: {error}"
            ))),
        }
    }

    fn pin_chat(&mut self, chat_id: ChatId, pinned: bool) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        if let Some(storage) = &self.storage {
            let _ = storage.set_pinned(&chat_id, pinned);
        }
    }

    fn mark_read(&mut self, chat_id: ChatId) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        if let Some(storage) = &self.storage {
            let _ = storage.mark_chat_read(&chat_id);
        }
    }

    fn load_history(&mut self, chat_id: ChatId, limit: usize) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let messages = match &self.storage {
            Some(storage) => storage
                .load_chat_history(&chat_id, limit.clamp(1, HISTORY_LIMIT))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.emit(SignalEvent::HistoryLoaded { chat_id, messages });
    }

    fn load_older_history(&mut self, chat_id: ChatId, before_id: MessageId, limit: usize) {
        let chat_id = self.canonical_chat_id(chat_id.as_str());
        let messages = match &self.storage {
            Some(storage) => storage
                .load_chat_history_before(&chat_id, &before_id, limit.clamp(1, HISTORY_LIMIT))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.emit(SignalEvent::OlderHistoryLoaded { chat_id, messages });
    }

    async fn import_desktop(&mut self) {
        let Some(storage) = &self.storage else {
            self.emit(SignalEvent::OperationError(
                "El almacén de Signal no está disponible; no se puede importar.".to_string(),
            ));
            return;
        };
        let media_dir = PersistedConfig::service_cache_dir("signal").join("media");
        let result = signal_import::import_signal_desktop(storage, &media_dir);

        match result {
            Ok(report) => {
                self.emit(SignalEvent::ImportFinished {
                    chats: report.chats,
                    messages: report.messages,
                });
                if let Ok(chats) = storage.load_chats_with_recent_messages() {
                    let mut chats = chats;
                    for chat in &mut chats {
                        chat.history_loaded = false;
                    }
                    for chat in &chats {
                        self.chat_names
                            .insert(chat.id.clone(), chat.contact_name.clone());
                    }
                    self.emit(SignalEvent::ChatsLoaded(chats));
                }
            }
            Err(error) => self.emit(SignalEvent::OperationError(format!(
                "No se pudo importar el historial de Signal Desktop: {error}"
            ))),
        }
    }

    fn handle_notification(&mut self, value: Value) {
        if value.get("method").and_then(Value::as_str) != Some("receive") {
            return;
        }
        let Some(params) = value.get("params") else {
            return;
        };
        // En modo multi-cuenta, ignorar notificaciones de cuentas que no son la
        // vinculada por Silfo. `signal-cli` usa el número como identificador de
        // cuenta si existe (`Manager.getSelfIdentifier()`); el ACI solo aparece en
        // cuentas sin número. Silfo guarda ambos, así que se aceptan los dos.
        // Algunas versiones omiten `account`; en ese caso se aceptan porque el
        // directorio de datos solo contiene esta cuenta.
        let incoming_account = params.get("account").and_then(Value::as_str);
        if !notification_account_is_own(
            self.account.as_deref(),
            self.number.as_deref(),
            incoming_account,
        ) {
            return;
        }
        // Modo automático: `params.envelope`. Modo suscripción: `params.result.envelope`.
        let envelope = params
            .get("envelope")
            .or_else(|| {
                params
                    .get("result")
                    .and_then(|result| result.get("envelope"))
            })
            .unwrap_or(&Value::Null);
        let timestamp = envelope
            .get("timestamp")
            .and_then(Value::as_i64)
            .unwrap_or_else(now_millis);
        let source_name = envelope
            .get("sourceName")
            .and_then(Value::as_str)
            .map(str::to_string);
        let source_number = envelope.get("sourceNumber").and_then(Value::as_str);
        let source_uuid = envelope.get("sourceUuid").and_then(Value::as_str);

        if let Some(data) = envelope.get("dataMessage")
            && let Some((chat_id, name)) =
                chat_target(data, source_number, source_uuid, source_name.as_deref())
        {
            let author = source_uuid
                .map(str::to_string)
                .or_else(|| source_number.map(str::to_string));
            self.push_message(chat_id, name, false, data, timestamp, author);
        }

        if let Some(reaction) = envelope
            .get("dataMessage")
            .and_then(|data| data.get("reaction"))
            && let Some((chat_id, _)) = envelope.get("dataMessage").and_then(|data| {
                chat_target(data, source_number, source_uuid, source_name.as_deref())
            })
        {
            let emoji = reaction
                .get("emoji")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let remove = reaction
                .get("remove")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let target = reaction
                .get("targetSentTimestamp")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if !emoji.is_empty() && target > 0 {
                let msg_id = MessageId::from_timestamp(target);
                let chat_id = self.canonical_chat_id(chat_id.as_str());
                self.apply_stored_reaction(&chat_id, &msg_id, &emoji, remove);
                self.emit(SignalEvent::ReactionReceived {
                    chat_id,
                    msg_id,
                    emoji,
                    remove,
                });
            }
        }

        if let Some(delete) = envelope
            .get("dataMessage")
            .and_then(|data| data.get("remoteDelete"))
            && let Some((chat_id, _)) = envelope.get("dataMessage").and_then(|data| {
                chat_target(data, source_number, source_uuid, source_name.as_deref())
            })
        {
            let target = delete
                .get("targetSentTimestamp")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if target > 0 {
                let msg_id = MessageId::from_timestamp(target);
                let chat_id = self.canonical_chat_id(chat_id.as_str());
                if let Some(storage) = &self.storage {
                    let _ = storage.delete_message(&chat_id, &msg_id);
                }
                self.emit(SignalEvent::MessageDeleted { chat_id, msg_id });
            }
        }

        if let Some(sent) = envelope
            .get("syncMessage")
            .and_then(|message| message.get("sentMessage"))
        {
            let destination_number = sent.get("destinationNumber").and_then(Value::as_str);
            let destination_uuid = sent
                .get("destinationUuid")
                .and_then(Value::as_str)
                .or_else(|| sent.get("destination").and_then(Value::as_str));
            if let Some((chat_id, name)) =
                chat_target(sent, destination_number, destination_uuid, None)
            {
                let own = self.number.clone().or_else(|| self.account.clone());
                self.push_message(chat_id, name, true, sent, timestamp, own);
            }
        }
    }

    fn push_message(
        &mut self,
        chat_id: ChatId,
        name: String,
        outgoing: bool,
        data: &Value,
        timestamp: i64,
        author: Option<String>,
    ) {
        // Un sobre puede traer solo el número o solo el ACI del remitente. Se
        // unifican al id canónico para no duplicar conversaciones.
        let chat_id = self.canonical_chat_id(&chat_id);
        let text = data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let (image_path, media_kind) = first_attachment(data);
        if text.is_empty() && image_path.is_none() {
            return;
        }

        let message_id = MessageId::from_timestamp(timestamp);
        let (reply_to_id, reply_to_preview) = match data.get("quote") {
            Some(quote) => {
                let quote_timestamp = quote.get("id").and_then(Value::as_i64).unwrap_or(0);
                let author = quote
                    .get("author")
                    .and_then(Value::as_str)
                    .unwrap_or("Alguien");
                let quote_text = quote.get("text").and_then(Value::as_str).unwrap_or("");
                (
                    (!MessageId::from_timestamp(quote_timestamp).is_zero())
                        .then(|| MessageId::from_timestamp(quote_timestamp)),
                    Some(format!("{author}: {}", single_line_preview(quote_text))),
                )
            }
            None => (None, None),
        };

        let preview_text = if text.is_empty() {
            match media_kind {
                MediaKind::Photo => "📷 Foto",
                MediaKind::Sticker => "✨ Sticker",
                MediaKind::Video => "🎞️ Vídeo",
                MediaKind::Audio => "🎵 Audio",
                MediaKind::Voice => "🎙️ Nota de voz",
                MediaKind::None => "📎 Archivo adjunto",
            }
            .to_string()
        } else {
            single_line_preview(&text)
        };
        let message = MockMessage {
            id: message_id,
            author_id: if outgoing {
                self.number.clone().or_else(|| self.account.clone())
            } else {
                author
            },
            sender: if outgoing {
                "Tú".to_string()
            } else {
                name.clone()
            },
            markup_text: if text.is_empty() {
                String::new()
            } else {
                escape_and_autolink_segment(&text)
            },
            preview_text,
            text,
            time: format_signal_timestamp(timestamp),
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
            reactions: Vec::new(),
            my_reaction: None,
            ttl_seconds: None,
            media_size: None,
            media_name: None,
            ephemeral_consumed: false,
        };

        self.chat_names
            .entry(chat_id.clone())
            .or_insert_with(|| name.clone());
        self.persist_message(&chat_id, &message);
        self.emit(SignalEvent::IncomingMessage {
            chat_id,
            contact_name: name,
            message,
        });
    }

    /// Traduce un id heredado (`sg_<número>`) al id canónico (`sg_<ACI>`) cuando
    /// `listContacts` conoce ambos. Los grupos no necesitan alias.
    fn canonical_chat_id(&self, chat_id: &str) -> ChatId {
        self.chat_aliases
            .get(chat_id)
            .map(|canonical| ChatId::new(canonical.clone()))
            .unwrap_or_else(|| ChatId::new(chat_id))
    }

    async fn ensure_sidecar(&mut self) -> Result<SidecarClient, String> {
        if let Some(client) = &self.sidecar {
            return Ok(client.clone());
        }

        self.acquire_lock()?;
        let binary = ensure_binary().await?;
        let data_dir = PersistedConfig::signal_data_dir();
        let args = vec![
            "--data-dir".to_string(),
            data_dir.display().to_string(),
            "jsonRpc".to_string(),
        ];
        let Sidecar { client, mut events } = Sidecar::spawn(&binary, &args).await?;

        self.sidecar_generation = self.sidecar_generation.wrapping_add(1);
        let generation = self.sidecar_generation;
        let notify_tx = self.notify_tx.clone();
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if notify_tx.send(event).is_err() {
                    return;
                }
            }
            let _ = internal_tx.send(Internal::SidecarClosed { generation });
        });

        self.sidecar = Some(client.clone());
        Ok(client)
    }

    fn acquire_lock(&mut self) -> Result<(), String> {
        if self.lock.is_some() {
            return Ok(());
        }
        let path = PersistedConfig::signal_data_dir().join(".silfo.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("No se pudo abrir el bloqueo de Signal: {e}"))?;
        file.try_lock_exclusive().map_err(|_| {
            "Otra instancia de Silfo ya está usando Signal. Cierra la otra ventana.".to_string()
        })?;
        self.lock = Some(file);
        Ok(())
    }

    async fn restart_sidecar(&mut self) {
        self.sidecar_generation = self.sidecar_generation.wrapping_add(1);
        if let Some(client) = self.sidecar.take() {
            client.shutdown().await;
        }
    }

    async fn shutdown(&mut self) {
        self.restart_sidecar().await;
    }
}

async fn run_signal_worker(
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<SignalCommand>,
    event_tx: std_mpsc::Sender<SignalEvent>,
) {
    let (internal_tx, mut internal_rx) = tokio_mpsc::unbounded_channel::<Internal>();
    let (notify_tx, mut notify_rx) = tokio_mpsc::unbounded_channel::<Value>();
    let diagnostic_tx = event_tx.clone();
    let mut worker = Worker::new(event_tx, internal_tx, notify_tx);
    worker.storage = match Storage::open("signal") {
        Ok(storage) => Some(storage),
        Err(error) => {
            let _ = diagnostic_tx.send(SignalEvent::OperationError(format!(
                "No se pudo abrir el almacén cifrado de Signal; el historial no se guardará: {error}"
            )));
            None
        }
    };

    loop {
        tokio::select! {
            command = cmd_rx.recv() => match command {
                Some(command) => worker.handle_command(command).await,
                None => break,
            },
            Some(internal) = internal_rx.recv() => worker.handle_internal(internal).await,
            Some(notification) = notify_rx.recv() => worker.handle_notification(notification),
        }
    }

    worker.shutdown().await;
}

/// Resuelve el binario sin descargarlo: variable explícita, copia gestionada o PATH.
fn resolve_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("SILFO_SIGNAL_CLI") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    let managed = PersistedConfig::signal_binary_path();
    if managed.is_file() {
        return Some(managed);
    }

    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let candidate = dir.join("signal-cli");
            candidate.is_file().then_some(candidate)
        })
    })
}

/// Descarga el paquete native oficial y lo verifica antes de extraerlo.
/// Se usa `curl` y `tar` del sistema para no añadir un cliente HTTP ni un
/// descompresor gzip completo al binario de Silfo.
async fn ensure_binary() -> Result<PathBuf, String> {
    if let Some(binary) = resolve_binary() {
        return Ok(binary);
    }

    let target = PersistedConfig::signal_binary_path();
    let Some(parent) = target.parent() else {
        return Err("La ruta del binario de Signal no tiene directorio padre.".to_string());
    };
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| format!("No se pudo crear el directorio de Signal: {e}"))?;

    let download = parent.join(format!(".signal-cli-{SIGNAL_CLI_VERSION}.tar.gz"));
    let output = tokio::process::Command::new("curl")
        .args(["-fL", "--retry", "3", "-o"])
        .arg(&download)
        .arg(SIGNAL_CLI_URL)
        .output()
        .await
        .map_err(|e| format!("No se pudo ejecutar curl para descargar Signal: {e}"))?;
    if !output.status.success() {
        let _ = tokio::fs::remove_file(&download).await;
        return Err(format!(
            "La descarga de signal-cli falló con estado {}.",
            output.status
        ));
    }

    // Hash en streaming: no cargar 113 MB en memoria durante la primera descarga.
    let mut file = tokio::fs::File::open(&download)
        .await
        .map_err(|e| format!("No se pudo leer la descarga de Signal: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|e| format!("No se pudo leer la descarga de Signal: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    drop(file);
    let hex = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if hex != SIGNAL_CLI_SHA256 {
        let _ = tokio::fs::remove_file(&download).await;
        return Err(
            "La descarga de signal-cli no coincide con el SHA-256 esperado; se descartó."
                .to_string(),
        );
    }

    let status = tokio::process::Command::new("tar")
        .arg("xzf")
        .arg(&download)
        .arg("-C")
        .arg(parent)
        .status()
        .await
        .map_err(|e| format!("No se pudo ejecutar tar para Signal: {e}"))?;
    let _ = tokio::fs::remove_file(&download).await;
    if !status.success() {
        return Err("No se pudo extraer el paquete de signal-cli.".to_string());
    }
    if !target.is_file() {
        return Err("El paquete de signal-cli no contenía el binario esperado.".to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).await;
    }

    Ok(target)
}

fn account_matches(account: &Value, aci: &str) -> bool {
    account.get("aci").and_then(Value::as_str) == Some(aci)
        || account.get("uuid").and_then(Value::as_str) == Some(aci)
}

fn read_saved_account() -> Option<(String, Option<String>)> {
    let content = fs::read_to_string(PersistedConfig::signal_config_path()).ok()?;
    let mut aci = None;
    let mut number = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "aci" if !value.trim().is_empty() => aci = Some(value.trim().to_string()),
                "number" if !value.trim().is_empty() => number = Some(value.trim().to_string()),
                _ => {}
            }
        }
    }
    aci.map(|aci| (aci, number))
}

fn write_saved_account(aci: &str, number: Option<&str>) -> Result<(), String> {
    let path = PersistedConfig::signal_config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("No se pudo crear la configuración de Signal: {e}"))?;
    }
    let content = format!(
        "# Cuenta de Signal vinculada por Silfo (sin claves)\naci={aci}\nnumber={}\n",
        number.unwrap_or("")
    );

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("No se pudo guardar la cuenta de Signal: {e}"))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("No se pudo guardar la cuenta de Signal: {e}"))?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    fs::write(&path, content)
        .map_err(|e| format!("No se pudo guardar la cuenta de Signal: {e}"))?;

    Ok(())
}

fn clear_saved_account() {
    let _ = fs::remove_file(PersistedConfig::signal_config_path());
}

/// `signal-cli` identifica la cuenta en las notificaciones `receive` con el
/// número si existe, o con el ACI si la cuenta no tiene número. Sin `account`
/// se acepta: el directorio de datos solo contiene la cuenta vinculada.
fn notification_account_is_own(
    own_aci: Option<&str>,
    own_number: Option<&str>,
    incoming: Option<&str>,
) -> bool {
    match incoming {
        None => true,
        Some(account) => Some(account) == own_aci || Some(account) == own_number,
    }
}

/// Mapa de ids heredados basados en número a ids canónicos basados en ACI.
/// Se nutre de `listContacts`, la única fuente que conoce ambos.
fn build_chat_aliases(contacts: &Value) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    let Some(items) = contacts.as_array() else {
        return aliases;
    };
    for contact in items {
        let number = contact.get("number").and_then(Value::as_str);
        let aci = contact
            .get("uuid")
            .and_then(Value::as_str)
            .or_else(|| contact.get("aci").and_then(Value::as_str));
        if let (Some(number), Some(aci)) = (number, aci) {
            aliases.insert(format!("sg_{number}"), format!("sg_{aci}"));
        }
    }
    aliases
}

/// Traduce una carga (`dataMessage` o `syncMessage.sentMessage`) a un chat de Silfo.
/// Los grupos usan `sg_group:<id base64>`; los directos, `sg_<ACI o número>`. El ACI
/// es estable y siempre viaja en el sobre; el número puede faltar (remitente sellado).
fn chat_target(
    data: &Value,
    number: Option<&str>,
    uuid: Option<&str>,
    name: Option<&str>,
) -> Option<(ChatId, String)> {
    if let Some(group) = data.get("groupInfo") {
        let group_id = group.get("groupId").and_then(Value::as_str)?;
        let group_name = group
            .get("groupName")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("Grupo de Signal");
        return Some((
            ChatId::new(format!("sg_group:{group_id}")),
            group_name.to_string(),
        ));
    }

    let identifier = uuid.or(number)?;
    Some((
        ChatId::new(format!("sg_{identifier}")),
        name.unwrap_or(identifier).to_string(),
    ))
}

fn first_attachment(data: &Value) -> (Option<PathBuf>, MediaKind) {
    let Some(attachments) = data.get("attachments").and_then(Value::as_array) else {
        return (None, MediaKind::None);
    };
    for attachment in attachments {
        let content_type = attachment
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(filename) = attachment.get("filename").and_then(Value::as_str) else {
            continue;
        };
        let path = PathBuf::from(filename);
        if !path.is_file() {
            continue;
        }
        let kind = if content_type.starts_with("image/") {
            if is_renderable_image_file(&path) {
                if content_type.contains("webp") && data.get("sticker").is_some() {
                    MediaKind::Sticker
                } else {
                    MediaKind::Photo
                }
            } else {
                MediaKind::None
            }
        } else if content_type.starts_with("video/") {
            MediaKind::Video
        } else if content_type.starts_with("audio/") {
            if content_type.contains("ogg") || data.get("voiceMessage").is_some() {
                MediaKind::Voice
            } else {
                MediaKind::Audio
            }
        } else {
            media_kind_from_path(&path)
        };
        return (Some(path), kind);
    }
    (None, MediaKind::None)
}

fn contact_name(contact: &Value) -> Option<String> {
    for key in ["name", "profileName", "nickName", "username"] {
        if let Some(value) = contact.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
    }
    let given = contact
        .get("givenName")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let family = contact
        .get("familyName")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let full = format!("{given} {family}").trim().to_string();
    (!full.is_empty()).then_some(full)
}

fn build_chats(
    contacts: &Value,
    groups: &Value,
    own_aci: &str,
    own_number: Option<&str>,
) -> Vec<ChatSession> {
    let mut chats = Vec::new();

    if let Some(items) = contacts.as_array() {
        for contact in items {
            let number = contact.get("number").and_then(Value::as_str);
            let aci = contact
                .get("uuid")
                .and_then(Value::as_str)
                .or_else(|| contact.get("aci").and_then(Value::as_str));
            let Some(identifier) = aci.or(number) else {
                continue;
            };
            if aci == Some(own_aci) || (number.is_some() && number == own_number) {
                continue;
            }
            let name = contact_name(contact).unwrap_or_else(|| identifier.to_string());
            chats.push(chat_session(
                ChatId::new(format!("sg_{identifier}")),
                name,
                ChatCategory::Direct,
            ));
        }
    }

    if let Some(items) = groups.as_array() {
        for group in items {
            let Some(group_id) = group.get("id").and_then(Value::as_str) else {
                continue;
            };
            if group.get("isMember").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let name = group
                .get("name")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("Grupo de Signal");
            chats.push(chat_session(
                ChatId::new(format!("sg_group:{group_id}")),
                name.to_string(),
                ChatCategory::GroupOrChannel,
            ));
        }
    }

    chats
}

fn chat_session(id: ChatId, name: String, category: ChatCategory) -> ChatSession {
    let initials = compute_initials(&name);
    let avatar_color_class = pick_avatar_color_class(&name);
    ChatSession {
        id,
        contact_name: name,
        initials,
        service_name: "Signal".to_string(),
        service_badge: "S".to_string(),
        service_css_class: "service-signal".to_string(),
        avatar_color_class,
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
        history_loaded: false,
        category,
        archived: false,
        muted: false,
        mute_until: None,
        folder_id: None,
        presence: None,
        messages: Vec::new(),
    }
}

fn format_signal_timestamp(timestamp_ms: i64) -> String {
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

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(i64::MAX)
}

/// Implementación del motor de Signal del `trait Backend`.
#[derive(Clone, Copy, Default)]
pub(crate) struct SignalBackend;

impl Backend for SignalBackend {
    type Command = SignalCommand;
    type Event = SignalEvent;

    fn descriptor(&self) -> &'static BackendDescriptor {
        crate::backends::descriptor(BackendKind::Signal)
    }

    fn spawn(
        &self,
        event_tx: std_mpsc::Sender<Self::Event>,
    ) -> tokio_mpsc::UnboundedSender<Self::Command> {
        spawn_signal_runtime(event_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn los_grupos_y_directos_usan_ids_estables() {
        let group = json!({"groupInfo": {"groupId": "abc=", "groupName": "Familia"}});
        assert_eq!(
            chat_target(&group, Some("+123"), None, None),
            Some((ChatId::new("sg_group:abc="), "Familia".to_string()))
        );

        // El ACI manda sobre el número: es estable aunque el sobre no traiga número.
        let direct = json!({});
        assert_eq!(
            chat_target(&direct, Some("+123"), Some("uuid-1"), Some("Ana")),
            Some((ChatId::new("sg_uuid-1"), "Ana".to_string()))
        );
        assert_eq!(
            chat_target(&direct, Some("+123"), None, Some("Ana")),
            Some((ChatId::new("sg_+123"), "Ana".to_string()))
        );
        assert_eq!(
            chat_target(&direct, None, Some("uuid-1"), None),
            Some((ChatId::new("sg_uuid-1"), "uuid-1".to_string()))
        );
    }

    #[test]
    fn el_numero_se_traduce_al_aci_canonico() {
        let contacts = json!([
            {"number": "+222", "uuid": "aci-ana", "name": "Ana"},
            {"number": "+333", "name": "Sin ACI"}
        ]);
        let aliases = build_chat_aliases(&contacts);

        assert_eq!(
            aliases.get("sg_+222").map(String::as_str),
            Some("sg_aci-ana")
        );
        assert!(!aliases.contains_key("sg_+333"));
    }

    #[test]
    fn las_notificaciones_aceptan_numero_o_aci() {
        assert!(notification_account_is_own(
            Some("aci-1"),
            Some("+123"),
            Some("+123")
        ));
        assert!(notification_account_is_own(
            Some("aci-1"),
            Some("+123"),
            Some("aci-1")
        ));
        assert!(notification_account_is_own(None, Some("+123"), None));
        assert!(!notification_account_is_own(
            Some("aci-1"),
            Some("+123"),
            Some("+999")
        ));
    }

    #[test]
    fn una_notificacion_del_numero_propio_llega_al_chat_por_aci() {
        let (event_tx, event_rx) = std_mpsc::channel();
        let (internal_tx, _internal_rx) = tokio_mpsc::unbounded_channel();
        let (notify_tx, _notify_rx) = tokio_mpsc::unbounded_channel();
        let mut worker = Worker::new(event_tx, internal_tx, notify_tx);
        worker.account = Some("aci-propio".to_string());
        worker.number = Some("+57300".to_string());
        // Sin `sourceUuid` en el sobre, el alias debe resolver número → ACI.
        worker.chat_aliases = build_chat_aliases(&json!([{"number": "+57311", "uuid": "aci-ana"}]));

        worker.handle_notification(json!({
            "method": "receive",
            "params": {
                "account": "+57300",
                "envelope": {
                    "timestamp": 1_796_264_423_478i64,
                    "sourceNumber": "+57311",
                    "sourceName": "Ana",
                    "dataMessage": {
                        "timestamp": 1_796_264_423_478i64,
                        "message": "Hola"
                    }
                }
            }
        }));

        match event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("la notificación debe producir un mensaje")
        {
            SignalEvent::IncomingMessage {
                chat_id,
                contact_name,
                message,
            } => {
                assert_eq!(chat_id, "sg_aci-ana");
                assert_eq!(contact_name, "Ana");
                assert_eq!(message.text, "Hola");
                assert!(!message.outgoing);
            }
            _ => panic!("evento inesperado"),
        }
    }

    #[test]
    fn una_notificacion_de_otra_cuenta_se_ignora() {
        let (event_tx, event_rx) = std_mpsc::channel();
        let (internal_tx, _internal_rx) = tokio_mpsc::unbounded_channel();
        let (notify_tx, _notify_rx) = tokio_mpsc::unbounded_channel();
        let mut worker = Worker::new(event_tx, internal_tx, notify_tx);
        worker.account = Some("aci-propio".to_string());
        worker.number = Some("+57300".to_string());

        worker.handle_notification(json!({
            "method": "receive",
            "params": {
                "account": "+57999",
                "envelope": {
                    "timestamp": 1i64,
                    "sourceNumber": "+57311",
                    "dataMessage": {"message": "ajeno"}
                }
            }
        }));

        assert!(event_rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn build_chats_excluye_la_propia_cuenta() {
        let contacts = json!([
            {"number": "+111", "uuid": "aci-yo", "name": "Yo"},
            {"number": "+222", "uuid": "aci-ana", "name": "Ana"},
            {"number": "+333", "name": "Beto"},
            {"uuid": "aci-4", "profileName": "Caro"}
        ]);
        let groups = json!([
            {"id": "g1", "name": "Grupo", "isMember": true},
            {"id": "g2", "name": "Ajeno", "isMember": false}
        ]);

        let chats = build_chats(&contacts, &groups, "aci-yo", Some("+111"));

        assert_eq!(chats.len(), 4);
        assert!(chats.iter().any(|chat| chat.id == "sg_aci-ana"));
        assert!(chats.iter().any(|chat| chat.id == "sg_+333"));
        assert!(chats.iter().any(|chat| chat.id == "sg_aci-4"));
        assert!(chats.iter().any(|chat| chat.id == "sg_group:g1"));
        assert!(!chats.iter().any(|chat| chat.id == "sg_+111"));
        assert!(!chats.iter().any(|chat| chat.id == "sg_aci-yo"));
        assert!(!chats.iter().any(|chat| chat.id == "sg_group:g2"));
    }

    #[test]
    fn el_nombre_del_contacto_tiene_respaldo() {
        assert_eq!(
            contact_name(&json!({"profileName": "Ana"})),
            Some("Ana".to_string())
        );
        assert_eq!(
            contact_name(&json!({"givenName": "Ana", "familyName": "Pérez"})),
            Some("Ana Pérez".to_string())
        );
        assert_eq!(contact_name(&json!({})), None);
    }

    #[test]
    fn una_cita_usa_el_timestamp_del_mensaje_citado() {
        let (event_tx, event_rx) = std_mpsc::channel();
        let (internal_tx, _internal_rx) = tokio_mpsc::unbounded_channel();
        let (notify_tx, _notify_rx) = tokio_mpsc::unbounded_channel();
        let mut worker = Worker::new(event_tx, internal_tx, notify_tx);

        worker.handle_notification(json!({
            "method": "receive",
            "params": {
                "envelope": {
                    "timestamp": 1_700_000_000_500i64,
                    "sourceNumber": "+57311",
                    "sourceName": "Ana",
                    "dataMessage": {
                        "timestamp": 1_700_000_000_500i64,
                        "message": "Respuesta",
                        "quote": {
                            "id": 1_700_000_000_000i64,
                            "author": "+57311",
                            "text": "Hola"
                        }
                    }
                }
            }
        }));

        match event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("la notificación debe producir un mensaje")
        {
            SignalEvent::IncomingMessage { message, .. } => {
                assert_eq!(message.id, MessageId::from_timestamp(1_700_000_000_500));
                assert_eq!(
                    message.reply_to_id,
                    Some(MessageId::from_timestamp(1_700_000_000_000))
                );
            }
            _ => panic!("evento inesperado"),
        }
    }

    #[test]
    fn un_timestamp_invalido_no_rompe_la_ui() {
        assert_eq!(format_signal_timestamp(i64::MAX), "Ahora");
    }

    #[test]
    fn el_backoff_del_sidecar_crece_y_se_limita_a_treinta_segundos() {
        let esperas: Vec<u64> = (0..8).map(|n| reconnect_backoff(n).as_secs()).collect();
        assert_eq!(esperas, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    #[ignore = "requiere signal-cli instalado y conexión con los servidores de Signal"]
    fn start_link_entrega_un_qr_y_cancelar_cierra_el_sidecar() {
        if resolve_binary().is_none() {
            eprintln!("signal-cli no está instalado; se omite la prueba");
            return;
        }
        let (event_tx, event_rx) = std_mpsc::channel();
        let commands = spawn_signal_runtime(event_tx);
        commands
            .send(SignalCommand::StartLink)
            .expect("el worker debe aceptar StartLink");

        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match event_rx.recv_timeout(remaining) {
                Ok(SignalEvent::QrReady { svg, url, .. }) => {
                    assert!(url.starts_with("sgnl://linkdevice"));
                    assert!(svg.contains("<svg"));
                    break;
                }
                Ok(SignalEvent::AuthError(error)) => panic!("Signal devolvió un error: {error}"),
                Ok(_) => continue,
                Err(_) => panic!("no llegó ningún QR de Signal a tiempo"),
            }
        }

        commands
            .send(SignalCommand::CancelLink)
            .expect("el worker debe aceptar CancelLink");
        drop(commands);
    }
}
