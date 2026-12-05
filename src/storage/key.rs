//! Obtención y respaldo de la clave de cifrado de cada almacén.
//!
//! La clave vive en el Keyring del sistema (KWallet / Secret Service en KDE). Si el
//! servicio de secretos no está disponible, Silfo usa un archivo local `0600` dentro
//! del directorio privado del servicio para no dejar la base inaccesible.

use crate::storage::StorageError;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const KEY_LEN: usize = 32;
const KEYRING_SERVICE: &str = "org.zachrikyel.silfo";
const KEY_FILE: &str = ".storage.key";

pub(crate) type StorageKey = [u8; KEY_LEN];

enum KeyringLookup {
    Found(StorageKey),
    Missing,
    Unavailable,
}

/// Devuelve la clave del servicio, creándola en el Keyring si es la primera vez.
///
/// Un fallo del Keyring no es fatal: se cae al archivo local `0600`. Cuando el
/// Keyring vuelve a estar disponible, la clave del archivo se migra a él y el
/// archivo se elimina.
pub(crate) fn resolve_key(service: &str, data_dir: &Path) -> Result<StorageKey, StorageError> {
    match keyring_lookup(service) {
        KeyringLookup::Found(key) => Ok(key),
        KeyringLookup::Missing | KeyringLookup::Unavailable => {
            let key = match read_key_file(data_dir) {
                Some(key) => key,
                None => random_key()?,
            };

            let stored = keyring_entry(service)
                .map(|entry| entry.set_password(&to_hex(&key)).is_ok())
                .unwrap_or(false);

            if stored {
                let _ = fs::remove_file(key_file_path(data_dir));
            } else if !key_file_path(data_dir).is_file() {
                write_key_file(data_dir, &key)?;
            }

            Ok(key)
        }
    }
}

/// Borra la credencial del Keyring. Los errores se ignoran: el objetivo es que
/// cerrar sesión no dependa de que el servicio de secretos responda.
pub(crate) fn forget_key(service: &str) {
    if let Some(entry) = keyring_entry(service) {
        let _ = entry.delete_credential();
    }
}

fn keyring_entry(service: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, &format!("storage-{service}")).ok()
}

fn keyring_lookup(service: &str) -> KeyringLookup {
    let Some(entry) = keyring_entry(service) else {
        return KeyringLookup::Unavailable;
    };

    match entry.get_password() {
        Ok(hex) => match from_hex(&hex) {
            Some(key) => KeyringLookup::Found(key),
            // Un valor corrupto se trata como ausente: se regenera y se sobrescribe.
            None => KeyringLookup::Missing,
        },
        Err(keyring::Error::NoEntry) => KeyringLookup::Missing,
        Err(_) => KeyringLookup::Unavailable,
    }
}

fn key_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_FILE)
}

fn read_key_file(data_dir: &Path) -> Option<StorageKey> {
    let content = fs::read_to_string(key_file_path(data_dir)).ok()?;
    from_hex(content.trim())
}

fn write_key_file(data_dir: &Path, key: &StorageKey) -> Result<(), StorageError> {
    fs::create_dir_all(data_dir)?;
    let path = key_file_path(data_dir);

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(to_hex(key).as_bytes())?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    fs::write(&path, to_hex(key))?;

    Ok(())
}

fn random_key() -> Result<StorageKey, StorageError> {
    let mut key = [0u8; KEY_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    Ok(key)
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn from_hex(text: &str) -> Option<StorageKey> {
    if text.len() != KEY_LEN * 2 {
        return None;
    }
    let mut key = [0u8; KEY_LEN];
    for (index, chunk) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let high = (chunk[0] as char).to_digit(16)?;
        let low = (chunk[1] as char).to_digit(16)?;
        key[index] = (high * 16 + low) as u8;
    }
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "silfo-key-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hex_ida_y_vuelta_conserva_los_32_bytes() {
        let key: StorageKey = std::array::from_fn(|i| i as u8);
        assert_eq!(to_hex(&key).len(), 64);
        assert_eq!(from_hex(&to_hex(&key)), Some(key));
        assert_eq!(from_hex("00"), None);
        assert_eq!(from_hex(&"zz".repeat(32)), None);
    }

    #[test]
    fn el_archivo_de_respaldo_tiene_permisos_privados() {
        let dir = temp_dir();
        let key = [9u8; KEY_LEN];

        write_key_file(&dir, &key).expect("debe escribirse la clave");
        assert_eq!(read_key_file(&dir), Some(key));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(key_file_path(&dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let _ = fs::remove_dir_all(dir);
    }
}
