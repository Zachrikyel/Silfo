//! Errores comunes de Silfo.
//!
//! Los motores traducen sus errores concretos a este tipo antes de publicarlos en la UI,
//! para que todos los servicios compartan el mismo vocabulario y el mismo tratamiento
//! (recuperable o terminal).

// Catálogo compartido: algunas variantes se usarán cuando lleguen los motores previstos.
#![allow(dead_code)]

use crate::backends::BackendKind;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SilfoError {
    #[error("{0}")]
    Config(String),
    #[error("No se pudo conectar con {kind:?}: {message}")]
    Connection { kind: BackendKind, message: String },
    #[error("{kind:?} requiere autenticación: {message}")]
    Authentication { kind: BackendKind, message: String },
    #[error("El motor {kind:?} no soporta esta operación: {operation}")]
    Unsupported {
        kind: BackendKind,
        operation: &'static str,
    },
    #[error("Error de E/S: {0}")]
    Io(#[from] std::io::Error),
}

impl SilfoError {
    /// Indica si tiene sentido reintentar la operación sin cambiar la configuración.
    pub(crate) fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::Connection { .. } | Self::Unsupported { .. } | Self::Io(_)
        )
    }
}
