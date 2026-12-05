#!/usr/bin/env bash
set -euo pipefail

# Compila el binario distribuible de Silfo. Las credenciales MTProto son del
# mantenedor: se inyectan al compilar y nunca se escriben en el repo.
: "${SILFO_TG_API_ID:?Falta SILFO_TG_API_ID en el entorno}"
: "${SILFO_TG_API_HASH:?Falta SILFO_TG_API_HASH en el entorno}"

# Validación local: Telegram exige un ID numérico y un hash de 32 hexadecimales.
# Los mensajes no incluyen los valores para no filtrarlos en logs ni en pantalla.
if [[ ! $SILFO_TG_API_ID =~ ^[0-9]+$ ]]; then
    echo "SILFO_TG_API_ID debe ser un número positivo." >&2
    exit 1
fi
if [[ ! $SILFO_TG_API_HASH =~ ^[0-9a-fA-F]{32}$ ]]; then
    echo "SILFO_TG_API_HASH debe tener exactamente 32 caracteres hexadecimales." >&2
    exit 1
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# option_env! se resuelve al compilar: forzar el recompilado evita reutilizar
# un artefacto con credenciales anteriores aunque el entorno haya cambiado.
touch src/config.rs
cargo build --release
mkdir -p dist
cp target/release/silfo dist/silfo

if [[ "${1:-}" == "--install" ]]; then
    install -m 755 dist/silfo "$HOME/.local/bin/silfo"
    echo "Silfo instalado en $HOME/.local/bin/silfo"
else
    echo "Release listo en dist/silfo"
fi
