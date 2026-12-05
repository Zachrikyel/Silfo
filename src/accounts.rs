//! Estado de las cuentas de Silfo, independiente del motor que las implementa.
//!
//! Solo se persiste si un servicio tiene sesión recordada. Los estados transitorios
//! (esperando QR, esperando 2FA, error) viven en memoria y nunca se escriben en disco.

use crate::backends::{BACKENDS, BackendKind, BackendStatus, descriptor};
use crate::config::PersistedConfig;
use std::collections::HashMap;
use std::fs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountState {
    LoggedOut,
    LoggingIn,
    AwaitingQr,
    Awaiting2fa,
    Connected,
    Error,
}

impl AccountState {
    pub(crate) fn is_connected(self) -> bool {
        matches!(self, Self::Connected)
    }
}

#[derive(Debug, Default)]
pub(crate) struct AccountStore {
    states: HashMap<BackendKind, AccountState>,
    remembered: HashMap<BackendKind, bool>,
}

impl AccountStore {
    pub(crate) fn load() -> Self {
        let mut store = Self::default();
        for backend in BACKENDS {
            store.states.insert(backend.kind, AccountState::LoggedOut);
            store.remembered.insert(backend.kind, false);
        }

        let Ok(content) = fs::read_to_string(PersistedConfig::accounts_path()) else {
            return store;
        };
        for (kind, connected) in parse_accounts_conf(&content) {
            store.remembered.insert(kind, connected);
            if connected && descriptor(kind).status == BackendStatus::Implemented {
                store.states.insert(kind, AccountState::LoggingIn);
            }
        }
        store
    }

    pub(crate) fn state(&self, kind: BackendKind) -> AccountState {
        self.states
            .get(&kind)
            .copied()
            .unwrap_or(AccountState::LoggedOut)
    }

    pub(crate) fn remembered(&self, kind: BackendKind) -> bool {
        self.remembered.get(&kind).copied().unwrap_or(false)
    }

    pub(crate) fn any_remembered(&self) -> bool {
        BACKENDS.iter().any(|backend| {
            backend.status == BackendStatus::Implemented && self.remembered(backend.kind)
        })
    }

    pub(crate) fn connected_kinds(&self) -> Vec<BackendKind> {
        BACKENDS
            .iter()
            .map(|backend| backend.kind)
            .filter(|kind| self.state(*kind).is_connected())
            .collect()
    }

    /// Servicios visibles en la columna de filtros: conectados o con sesión
    /// recordada (aunque estén reconectando tras un corte transitorio).
    pub(crate) fn active_or_remembered_kinds(&self) -> Vec<BackendKind> {
        BACKENDS
            .iter()
            .filter(|backend| backend.status == BackendStatus::Implemented)
            .map(|backend| backend.kind)
            .filter(|kind| self.state(*kind).is_connected() || self.remembered(*kind))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_remembered_in_memory(&mut self, kind: BackendKind, remembered: bool) {
        self.remembered.insert(kind, remembered);
    }

    pub(crate) fn set_state(&mut self, kind: BackendKind, state: AccountState) {
        self.states.insert(kind, state);
    }

    pub(crate) fn mark_connected(&mut self, kind: BackendKind) {
        self.apply(kind, AccountState::Connected, true);
    }

    pub(crate) fn mark_logged_out(&mut self, kind: BackendKind) {
        self.apply(kind, AccountState::LoggedOut, false);
    }

    fn apply(&mut self, kind: BackendKind, state: AccountState, remember: bool) {
        self.states.insert(kind, state);
        self.remembered.insert(kind, remember);
        self.persist();
    }

    fn persist(&self) {
        let path = PersistedConfig::accounts_path();
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Ok(mut file) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
            {
                use std::io::Write;
                let _ = file.write_all(serialize_accounts_conf(&self.remembered).as_bytes());
            }
        }
        #[cfg(not(unix))]
        let _ = fs::write(path, serialize_accounts_conf(&self.remembered));
    }
}

fn account_key(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Telegram => "telegram",
        BackendKind::Signal => "signal",
        BackendKind::WhatsApp => "whatsapp",
        BackendKind::WhatsAppBusiness => "whatsapp_business",
        BackendKind::Messenger => "messenger",
        BackendKind::Discord => "discord",
        #[cfg(test)]
        BackendKind::Mock => "mock",
    }
}

fn parse_accounts_conf(content: &str) -> HashMap<BackendKind, bool> {
    let mut result = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let connected = matches!(value.trim(), "connected" | "true" | "1");
        for backend in BACKENDS {
            if account_key(backend.kind) == key {
                result.insert(backend.kind, connected);
                break;
            }
        }
    }
    result
}

fn serialize_accounts_conf(remembered: &HashMap<BackendKind, bool>) -> String {
    let mut lines = vec!["# Cuentas recordadas por Silfo (sin secretos)".to_string()];
    for backend in BACKENDS {
        let connected = remembered.get(&backend.kind).copied().unwrap_or(false);
        lines.push(format!(
            "{}={}",
            account_key(backend.kind),
            if connected { "connected" } else { "logged_out" }
        ));
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analizar_conf_debe_leer_solo_servicios_conocidos() {
        let parsed = parse_accounts_conf(
            "# comentario\ntelegram=connected\nwhatsapp=logged_out\ninventado=connected\n",
        );

        assert_eq!(parsed.get(&BackendKind::Telegram), Some(&true));
        assert_eq!(parsed.get(&BackendKind::WhatsApp), Some(&false));
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn serializar_conf_no_debe_incluir_secretos() {
        let mut remembered = HashMap::new();
        remembered.insert(BackendKind::Telegram, true);
        remembered.insert(BackendKind::Signal, false);

        let serialized = serialize_accounts_conf(&remembered);

        assert!(serialized.contains("telegram=connected"));
        assert!(serialized.contains("signal=logged_out"));
        assert!(!serialized.to_lowercase().contains("hash"));
    }

    #[test]
    fn estado_de_cuenta_debe_controlar_la_lista_de_servicios() {
        let mut store = AccountStore::default();
        store
            .states
            .insert(BackendKind::Telegram, AccountState::Connected);
        store
            .states
            .insert(BackendKind::Signal, AccountState::AwaitingQr);
        store
            .states
            .insert(BackendKind::WhatsApp, AccountState::LoggedOut);

        let connected = store.connected_kinds();

        assert_eq!(connected, vec![BackendKind::Telegram]);
    }
}
