//! Persistencia de preferencias y credenciales de Silfo.

use crate::error::SilfoError;
use crate::model::ExpandDirection;
use std::env;
use std::fs;
use std::path::PathBuf;

/// Credenciales MTProto de la aplicación. Se inyectan al compilar (preferido) o se
/// reutilizan las que ya hubiera guardado Silfo; nunca se muestran en la interfaz.
#[derive(Clone)]
pub(crate) struct TelegramApiCredentials {
    pub(crate) api_id: i32,
    pub(crate) api_hash: String,
}

/// Valida el API ID sin incluir su valor en el error.
fn parse_api_id(id: &str) -> Result<i32, SilfoError> {
    match id.parse::<i32>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(SilfoError::Config(
            "El API ID de Telegram inyectado al compilar no es un número positivo válido."
                .to_string(),
        )),
    }
}

/// Telegram exige 32 caracteres hexadecimales. Rechazar copias con caracteres
/// sobrantes evita confundir un error local con un `api_id_invalid` del servidor.
fn parse_api_hash(hash: &str) -> Result<String, SilfoError> {
    if hash.len() != 32 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SilfoError::Config(
            "El API hash de Telegram inyectado al compilar no es válido: debe tener exactamente 32 caracteres hexadecimales y sin espacios.".to_string(),
        ));
    }
    Ok(hash.to_ascii_lowercase())
}

// Límites del panel flotante y de la columna de contactos.
pub(crate) const DEFAULT_PANEL_W: i32 = 360;
pub(crate) const DEFAULT_PANEL_H: i32 = 450;
pub(crate) const MIN_PANEL_W: i32 = 270;
pub(crate) const MAX_PANEL_W: i32 = 640;
pub(crate) const MIN_PANEL_H: i32 = 270;
pub(crate) const MAX_PANEL_H: i32 = 760;
pub(crate) const DEFAULT_CONTACTS_COL_W: i32 = 320;
pub(crate) const MIN_CONTACTS_COL_W: i32 = 210;
pub(crate) const MAX_CONTACTS_COL_W: i32 = 680;

pub(crate) struct PersistedConfig {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) direction: ExpandDirection,
    pub(crate) use_overlay_layer: bool,
    pub(crate) panel_w: i32,
    pub(crate) panel_h: i32,
    pub(crate) win_w: i32,
    pub(crate) win_h: i32,
    pub(crate) contacts_col_w: i32,
    pub(crate) welcome_seen: bool,
    pub(crate) sidebar_hidden: bool,
    /// Valores heredados de versiones antiguas de `silfo.conf`. Nunca se vuelven a
    /// escribir: las credenciales de la app se inyectan al compilar.
    pub(crate) tg_api_id: String,
    pub(crate) tg_api_hash: String,
}

impl PersistedConfig {
    pub(crate) fn config_dir() -> PathBuf {
        let base = env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".config")
            });
        let dir = base.join("silfo");
        // La carpeta guarda sesiones y metadatos: solo el usuario debe poder entrar.
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        dir
    }

    pub(crate) fn cache_dir() -> PathBuf {
        let base = env::var("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".cache")
            });
        base.join("silfo")
    }

    /// Directorio de caché aislado por servicio (`~/.cache/silfo/<servicio>/`).
    pub(crate) fn service_cache_dir(service: &str) -> PathBuf {
        let dir = Self::cache_dir().join(service);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub(crate) fn avatars_dir() -> PathBuf {
        let dir = Self::service_cache_dir("telegram").join("avatars");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    /// Directorio de datos persistentes (no configuración): sesiones de motores,
    /// binarios descargados y adjuntos. Se separa de `~/.config` para no mezclar
    /// secretos de sesión con preferencias legibles.
    pub(crate) fn data_dir() -> PathBuf {
        let base = env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".local/share")
            });
        base.join("silfo")
    }

    /// Directorio de datos aislado por servicio (`~/.local/share/silfo/<servicio>/`).
    pub(crate) fn service_data_dir(service: &str) -> PathBuf {
        let dir = Self::data_dir().join(service);
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        dir
    }

    /// Datos privados de `signal-cli` (claves y base de datos de la cuenta).
    /// signal-cli exige acceso total del usuario; se crea con permisos 0700.
    pub(crate) fn signal_data_dir() -> PathBuf {
        let dir = Self::data_dir().join("signal-cli");
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        dir
    }

    /// Binario de `signal-cli` gestionado por Silfo. Cambiarlo en disco y reiniciar
    /// actualiza Signal sin recompilar la aplicación.
    pub(crate) fn signal_binary_path() -> PathBuf {
        Self::data_dir().join("bin").join("signal-cli")
    }

    /// Metadatos de la cuenta de Signal vinculada (ACI y número, sin claves).
    pub(crate) fn signal_config_path() -> PathBuf {
        Self::config_dir().join("signal.conf")
    }

    pub(crate) fn media_dir() -> PathBuf {
        let dir = Self::service_cache_dir("telegram").join("media");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub(crate) fn config_path() -> PathBuf {
        Self::config_dir().join("silfo.conf")
    }

    /// Ruta del archivo de configuración usada antes del renombrado a Silfo.
    pub(crate) fn legacy_config_path() -> PathBuf {
        Self::config_dir().join("fase1_state.conf")
    }

    /// Rutas heredadas de la sesión SQLite de Telegram. La sesión vive ahora cifrada
    /// en el almacén del servicio; estas rutas solo se usan para limpiarlas.
    pub(crate) fn legacy_telegram_session_paths() -> Vec<PathBuf> {
        vec![
            Self::config_dir().join("telegram.session"),
            Self::data_dir().join("telegram").join("session.sqlite"),
        ]
    }

    /// Archivo con el estado de las cuentas recordadas. No contiene credenciales.
    pub(crate) fn accounts_path() -> PathBuf {
        Self::config_dir().join("accounts.conf")
    }

    /// Resuelve las credenciales de la API de Telegram sin pedírselas al usuario.
    ///
    /// Prioridad: variables de entorno en ejecución → variables inyectadas al
    /// compilar → valores heredados de `silfo.conf`.
    ///
    /// Las variables de entorno evitan recompilar para cambiar credenciales y
    /// permiten un lanzador que las lea de un archivo privado. Los valores se
    /// validan antes de enviarlos a MTProto y nunca forman parte de los errores.
    pub(crate) fn telegram_api_credentials(&self) -> Result<TelegramApiCredentials, SilfoError> {
        const BUILD_ID: Option<&str> = option_env!("SILFO_TG_API_ID");
        const BUILD_HASH: Option<&str> = option_env!("SILFO_TG_API_HASH");

        let runtime = match (
            env::var("SILFO_TG_API_ID").ok(),
            env::var("SILFO_TG_API_HASH").ok(),
        ) {
            (Some(id), Some(hash)) if !id.trim().is_empty() && !hash.trim().is_empty() => {
                Some((id, hash))
            }
            _ => None,
        };
        let (id, hash) = if let Some((id, hash)) = runtime {
            (id.trim().to_string(), hash.trim().to_string())
        } else {
            match (BUILD_ID, BUILD_HASH) {
                (Some(id), Some(hash)) if !id.trim().is_empty() && !hash.trim().is_empty() => {
                    (id.trim().to_string(), hash.trim().to_string())
                }
                _ => (
                    self.tg_api_id.trim().to_string(),
                    self.tg_api_hash.trim().to_string(),
                ),
            }
        };
        let (id, hash) = (id.as_str(), hash.as_str());

        if id.is_empty() || hash.is_empty() {
            return Err(SilfoError::Config(
                "Silfo no tiene credenciales de API de Telegram. Recompila con SILFO_TG_API_ID y SILFO_TG_API_HASH (no hace falta ponerlas en la interfaz).".to_string(),
            ));
        }
        let api_id = parse_api_id(id)?;
        let api_hash = parse_api_hash(hash)?;

        Ok(TelegramApiCredentials { api_id, api_hash })
    }

    pub(crate) fn load() -> Self {
        let mut cfg = PersistedConfig {
            x: 48,
            y: 140,
            direction: ExpandDirection::Vertical,
            use_overlay_layer: true,
            panel_w: DEFAULT_PANEL_W,
            panel_h: DEFAULT_PANEL_H,
            win_w: 1040,
            win_h: 680,
            contacts_col_w: DEFAULT_CONTACTS_COL_W,
            welcome_seen: false,
            sidebar_hidden: false,
            tg_api_id: env::var("TG_API_ID").unwrap_or_default(),
            tg_api_hash: env::var("TG_API_HASH").unwrap_or_default(),
        };

        let path = if Self::config_path().exists() {
            Self::config_path()
        } else {
            Self::legacy_config_path()
        };
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((key, val)) = line.split_once('=') {
                    let key = key.trim();
                    let val = val.trim();
                    match key {
                        "pos" => {
                            let coords: Vec<&str> = val.split(',').collect();
                            if coords.len() == 2
                                && let (Ok(x), Ok(y)) =
                                    (coords[0].parse::<i32>(), coords[1].parse::<i32>())
                            {
                                cfg.x = x.max(0);
                                cfg.y = y.max(0);
                            }
                        }
                        "direction" => {
                            cfg.direction = ExpandDirection::from_str(val);
                        }
                        "layer" => {
                            cfg.use_overlay_layer = val != "top";
                        }
                        "panel_size" => {
                            let dims: Vec<&str> = val.split(',').collect();
                            if dims.len() == 2
                                && let (Ok(w), Ok(h)) =
                                    (dims[0].parse::<i32>(), dims[1].parse::<i32>())
                            {
                                cfg.panel_w = w.clamp(MIN_PANEL_W, MAX_PANEL_W);
                                cfg.panel_h = h.clamp(MIN_PANEL_H, MAX_PANEL_H);
                            }
                        }
                        "win_size" => {
                            let dims: Vec<&str> = val.split(',').collect();
                            if dims.len() == 2
                                && let (Ok(w), Ok(h)) =
                                    (dims[0].parse::<i32>(), dims[1].parse::<i32>())
                            {
                                cfg.win_w = w.clamp(760, 1920);
                                cfg.win_h = h.clamp(480, 1080);
                            }
                        }
                        "contacts_col_w" => {
                            if let Ok(w) = val.parse::<i32>() {
                                cfg.contacts_col_w =
                                    w.clamp(MIN_CONTACTS_COL_W, MAX_CONTACTS_COL_W);
                            }
                        }
                        "welcome_seen" => {
                            cfg.welcome_seen = matches!(val, "true" | "1" | "yes");
                        }
                        "sidebar_hidden" => {
                            cfg.sidebar_hidden = matches!(val, "true" | "1" | "yes");
                        }
                        "tg_api_id" => {
                            if !val.is_empty() {
                                cfg.tg_api_id = val.to_string();
                            }
                        }
                        "tg_api_hash" if !val.is_empty() => {
                            cfg.tg_api_hash = val.to_string();
                        }
                        _ => {}
                    }
                }
            }
        }
        cfg
    }

    /// Serializa solo preferencias no sensibles. Las credenciales de la app y los
    /// metadatos de cuentas nunca forman parte de `silfo.conf`.
    pub(crate) fn to_conf(&self) -> String {
        format!(
            "# Configuración guardada de Silfo\npos={},{}\ndirection={}\nlayer={}\npanel_size={},{}\nwin_size={},{}\ncontacts_col_w={}\nwelcome_seen={}\nsidebar_hidden={}\n",
            self.x,
            self.y,
            self.direction.as_str(),
            if self.use_overlay_layer {
                "overlay"
            } else {
                "top"
            },
            self.panel_w,
            self.panel_h,
            self.win_w,
            self.win_h,
            self.contacts_col_w,
            if self.welcome_seen { "true" } else { "false" },
            if self.sidebar_hidden { "true" } else { "false" },
        )
    }

    pub(crate) fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let content = self.to_conf();
        // Aunque ya no se guardan credenciales, el archivo sigue siendo privado.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if let Ok(mut file) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
            {
                use std::io::Write;
                let _ = file.write_all(content.as_bytes());
                // Un archivo preexistente con permisos laxos también se corrige.
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
        }
        #[cfg(not(unix))]
        let _ = fs::write(path, content);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_CONTACTS_COL_W, DEFAULT_PANEL_H, DEFAULT_PANEL_W, parse_api_hash, parse_api_id,
    };

    #[test]
    fn api_hash_acepta_32_hexadecimales_y_normaliza_minusculas() {
        let hash = "0123456789ABCDEF0123456789ABCDEF";
        assert_eq!(parse_api_hash(hash).unwrap(), hash.to_ascii_lowercase());
    }

    #[test]
    fn api_hash_rechaza_caracteres_sobrantes() {
        let hash = "0123456789abcdef0123456789abcdefu";
        assert!(parse_api_hash(hash).is_err());
        assert!(parse_api_hash("0123456789abcdef0123456789abcdef").is_ok());
    }

    #[test]
    fn api_id_rechaza_valores_no_positivos() {
        assert_eq!(parse_api_id("123").unwrap(), 123);
        assert!(parse_api_id("0").is_err());
        assert!(parse_api_id("abc").is_err());
    }

    #[test]
    fn la_configuracion_guardada_no_contiene_credenciales() {
        let cfg = crate::config::PersistedConfig {
            x: 1,
            y: 2,
            direction: crate::model::ExpandDirection::Vertical,
            use_overlay_layer: true,
            panel_w: DEFAULT_PANEL_W,
            panel_h: DEFAULT_PANEL_H,
            win_w: 1040,
            win_h: 680,
            contacts_col_w: DEFAULT_CONTACTS_COL_W,
            welcome_seen: true,
            sidebar_hidden: false,
            tg_api_id: "12345".to_string(),
            tg_api_hash: "0123456789abcdef0123456789abcdef".to_string(),
        };

        let conf = cfg.to_conf();

        assert!(conf.contains("welcome_seen=true"));
        assert!(!conf.contains("tg_api"));
        assert!(!conf.contains("api_hash"));
        assert!(!conf.contains("12345"));
    }
}
