# Silfo — Hoja del Proyecto

## Visión

**Silfo** es un cliente de mensajería unificado y de código abierto para Linux que reúne los principales servicios de mensajería en una sola aplicación nativa de bajo consumo de memoria. Su rasgo distintivo son los chats flotantes tipo burbujas de Android: una burbuja por conversación sobre el escritorio que despliega un panel compacto para responder sin tapar el trabajo principal.

El objetivo principal es **Nobara / Fedora con KDE Plasma sobre Wayland**. El nombre definitivo del proyecto es **Silfo** (anteriormente *Burbujas*).

## Problema

Atender conversaciones hoy obliga a mantener abiertas varias aplicaciones de escritorio o pestañas web en paralelo. Esto dispara el consumo de RAM a niveles insostenibles (por ejemplo, ZapZap ~940 MiB + Signal Desktop ~500 MiB + Telegram Desktop ~700 MiB ≈ **2.140 MiB**) y vuelve tedioso alternar entre ventanas o escritorios, rompiendo el foco del trabajo principal.

## Funcionalidades

Silfo ofrece dos modos de uso sincronizados sobre el mismo núcleo: **Modo Ventana** (prioridad inicial) y **Modo Burbujas**. Todos los servicios activos funcionan en paralelo, pero de forma completamente aislada entre sí.

### Modo Ventana (prioridad)

Interfaz principal de escritorio con distribución en **3 columnas**:

1. **Columna 1 (barra lateral izquierda de servicios):**
   - Botón para contraer u ocultar la primera columna.
   - Botón de cambio rápido a Modo Burbujas.
   - Ícono por cada servicio conectado con contador de mensajes no leídos.
   - Botón de menú (hamburguesa / ajustes) al final para gestionar cuentas y preferencias de Silfo.
2. **Columna 2 (lista de chats — ancho ajustable y persistente):**
   - **División superior:** buscador de contactos y mensajes.
   - **División intermedia:** barra de pestañas/filtros dinámicos (todos los chats, privados, grupos, canales, comunidades, silenciados/archivados), adaptada a las categorías que soporte cada servicio.
   - **División inferior:** lista de conversaciones con chats fijados (*pinned*) y acceso a archivados, manteniendo su estado de lectura e historial.
3. **Columna 3 (conversación activa — 4 divisiones horizontales):**
   - **Encabezado:** foto de perfil, nombre/estado y acciones soportadas por el servicio (llamada de voz, videollamada, búsqueda dentro del chat y menú de opciones del chat: archivar, silenciar, marcar leído/no leído, vaciar o eliminar).
   - **Barra de fijados:** acceso rápido a los mensajes fijados (*pinned*) del chat cuando existan.
   - **Área de mensajes:** mensajes entrantes y salientes con renderizado nativo de imágenes, álbumes, enlaces clicables, documentos, audios, notas de voz, videos, GIFs, stickers, respuestas citadas, reacciones bajo demanda y opciones contextuales (responder, editar, copiar, eliminar).
   - **Barra de entrada:** composición de mensajes, selector de emojis/stickers, adjuntos, notas de voz y banner contextual al responder o editar.

### Modo Burbujas

Interfaz flotante para responder sin cambiar de ventana:

- Una burbuja por conversación activa con foto de perfil, insignia del servicio en la esquina inferior y contador de no leídos en la esquina superior.
- Burbuja maestra con el ícono de Silfo para expandir o contraer la tira de burbujas.
- Un clic sobre una burbuja abre un panel compacto que encapsula únicamente la **Columna 3** (conversación activa), nunca la aplicación completa.
- Posición libre mediante arrastre sobre el escritorio, persistida en configuración hasta que el usuario la mueva.
- Orientación configurable en ajustes:
  - **Vertical:** panel de chat junto a la burbuja.
  - **Horizontal:** panel de chat debajo de la burbuja.
- **Cerrar** una burbuja la oculta hasta recibir un nuevo mensaje; **minimizarla** contrae el panel pero mantiene visible la burbuja.
- Se renderizan sobre ventanas normales, pero **nunca** sobre aplicaciones en pantalla completa.

## Decisiones de Arquitectura y Producto

- **Plataforma objetivo:** Fedora / Nobara con KDE Plasma sobre Wayland. No se prioriza compatibilidad genérica con otras distros ni con X11.
- **Burbujas flotantes:** superficies `gtk4-layer-shell` en capa `overlay` (soportada por KWin), con arrastre por márgenes y persistencia local.
- **Pantalla completa:** las burbujas no se superponen a aplicaciones en pantalla completa por diseño.
- **Interfaz 100 % nativa:** Rust + **GTK4** + **`gtk4-layer-shell`**. El panel de chat es siempre nativo y nunca incrusta una webview.
- **Desacoplamiento total por contrato:** la UI solo conoce un `trait Backend` común y sus capacidades declaradas; nunca depende de detalles de protocolo de ningún servicio.
- **Aislamiento de fallos y datos:** cada servicio ejecuta su propio motor asíncrono y su propio almacén persistente; si un servicio falla o se desconecta, los demás continúan operando sin caídas.
- **Seguridad de cuentas:** se priorizan APIs, protocolos o clientes oficiales para evitar bloqueos o pérdida de cuentas.
- **Meta de memoria:** **1.500 MiB** para el conjunto completo (margen máximo de **2.000 MiB** si se incorporan sesiones de WhatsApp en Fase Secundaria).
- **Alcance inicial (Fase Principal):** Telegram y Signal.
- **Alcance diferido (Fase Secundaria):** WhatsApp, WhatsApp Business, Discord y Messenger.

## Diseño UI

Estética inspirada en **Material 3** con acentos *liquid glass*, esquinas redondeadas, transiciones fluidas e integración limpia con el tema del escritorio. Las referencias visuales y animaciones de apoyo se agrupan en la carpeta `Inspiracion/` del repositorio (si aplica).

**Pantallas confirmadas:**
- **Bienvenida:** ícono de Silfo, resumen breve y botón de inicio.
- **Conexión de servicios (primer inicio):** selector de servicios disponibles; cada servicio abre su propio flujo de vinculación (QR / 2FA).
- **Pantalla principal:** arranque directo en Modo Ventana.

**Diseño evolutivo:** el detalle fino de microinteracciones, menús contextuales y temas se refina iterativamente sobre la UI funcional con datos simulados.

## Arquitectura Técnica

La arquitectura separa estrictamente **2 interfaces (Ventana y Burbujas) → 1 núcleo de estado y almacén → N motores independientes**.

| Servicio | Motor / Vía prevista | Riesgo | Fase |
| --- | --- | --- | --- |
| **Telegram** | MTProto nativo en Rust (`grammers-client`), inicio por QR + 2FA | Bajo | Principal |
| **Signal** | `signal-cli` native (GraalVM) como subproceso *sidecar* vía JSON-RPC (`stdin`/`stdout`) | Medio (cliente comunitario, proceso aislado) | Principal |
| **WhatsApp / WA Business** | A evaluar en prototipo aislado (WebKitGTK oculta vs. puente IPC) según consumo real de RAM | Medio-Alto (RAM y términos de servicio) | Secundaria |
| **Discord** | Diferido hasta estabilización de su migración oficial a Rust | Alto | Diferida |
| **Messenger** | Sin vía oficial estable; fuera de alcance actual | Alto | Diferida |

### 1. Núcleo y Contrato Común (`src/backends/mod.rs` y `src/error.rs`)

- **Identificadores opacos:** todos los chats y mensajes usan tipos de dominio propios basados en `String` (`ChatId(String)`, `MessageId(String)`), nunca enteros `i32` ligados a Telegram. Así Telegram (IDs numéricos), Signal (ACI + timestamps) y futuros servicios conviven sin fricción ni bloqueos para editar, borrar o reaccionar.
- **Descriptor y capacidades (`BackendCapabilities`):** cada motor declara en tiempo de ejecución qué soporta (`supports_edit`, `supports_delete`, `supports_reactions`, `supports_replies`, `supports_folders`, `supports_read_sync`, `supports_calls`, etc.). La UI oculta o desactiva cualquier acción no soportada por el servicio activo.
- **Comunicación asíncrona:** cada motor vive en su propia tarea/runtime de `tokio` y se comunica con el hilo principal de GTK4 mediante canales tipados (`BackendCommand` → motor / `BackendEvent` → UI).
- **Catálogo de errores (`src/error.rs`):** errores tipados compartidos (autenticación, red, proceso caído, límite de tasa, formato inválido) que la UI traduce a avisos claros sin tumbar la aplicación.
- **Motor de pruebas (`src/backends/mock.rs`):** implementa el mismo `trait Backend` sin red para construir, validar y probar la UI completa antes de conectar servicios reales.

### 2. Almacén Persistente Aislado (`src/storage/`)

Cada servicio posee su propia base de datos local independiente bajo `~/.local/share/silfo/<servicio>/` (permisos `0700`) para garantizar aislamiento de fallos y portabilidad:

- **Cifrado y llaves:** SQLite con **SQLCipher**, almacenando la clave en el **Keyring del sistema** (KWallet / Secret Service) con estrategia de *fallback* controlada si el keyring no está disponible.
- **Datos almacenados:** metadatos de chats, categorías/carpetas, estado de lectura (`read_inbox`, `read_outbox`), historial local de mensajes, mapeos de alias (p. ej. número ↔ ACI en Signal) y rutas a caché multimedia.
- **Caché de archivos y avatares:** directorio separado por servicio en `~/.cache/silfo/<servicio>/` con limpieza acotada para no inflar disco ni RAM.
- **Configuración no sensible:** geometría de ventana, ancho de columna 2, posición/orientación de burbujas y preferencias visuales en `~/.config/silfo/config.toml` (o `.conf`), sin guardar secretos ni credenciales de usuario.

### 3. Motor de Telegram (`src/backends/telegram.rs`)

- **Protocolo:** MTProto directo en Rust mediante `grammers-client` + sesión SQLite dedicada (`~/.local/share/silfo/telegram/`).
- **Autenticación:** inicio de sesión por **código QR** (con soporte de contraseña **2FA** SRP). Las credenciales de aplicación (`api_id` / `api_hash`) pertenecen a la app Silfo y se inyectan en tiempo de compilación, nunca se solicitan al usuario final ni se guardan en el repositorio.
- **Sincronización en tiempo real:** flujo continuo de eventos (`stream_updates`) para mensajes nuevos, ediciones, borrados, reacciones y estados de lectura bidireccionales con otros dispositivos.
- **Capacidades principales:** chats privados, grupos, canales, archivados/silenciados, descarga bajo demanda de avatares, fotos proporcionales, álbumes agrupados, stickers, respuestas citadas, edición, borrado y reacciones bajo demanda.

### 4. Motor de Signal y Sidecar Reutilizable (`src/backends/sidecar.rs` y `src/backends/signal.rs`)

Signal no ofrece API oficial para terceros. En lugar de enlazar bibliotecas externas con licencia incompatible o alto costo de mantenimiento ante cambios de protocolo, Silfo ejecuta **`signal-cli` native (GraalVM, sin Java)** como **proceso auxiliar aislado**:

- **Ventaja operativa y de licencia:** actualizar Signal solo requiere sustituir el binario en disco y reiniciar el subproceso, sin recompilar Silfo. Al correr en proceso separado, su licencia GPL-3.0 permanece aislada y un fallo de Signal nunca cierra Silfo ni desconecta Telegram.
- **Puente genérico (`src/backends/sidecar.rs`):** reutilizable para cualquier motor futuro basado en IPC/JSON-RPC:
  - lanza el subproceso con `tokio::process` (`stdin`/`stdout`/`stderr` separados y `kill_on_drop(true)`);
  - separa lectura y escritura en tareas independientes;
  - empareja cada petición con su respuesta mediante `id` numérico (`oneshot` + timeout por petición);
  - enruta notificaciones sin `id` (`receive`) por un canal dedicado;
  - conserva un buffer acotado de `stderr` para diagnóstico y detección de binario caducado;
  - falla limpiamente las peticiones pendientes si el subproceso muere y permite reinicio controlado.
- **Contrato de Signal (`src/backends/signal.rs`):**
  - vinculación como dispositivo secundario: `startLink` → `deviceLinkUri` → renderizado de QR → `finishLink`;
  - operaciones principales: `listAccounts`, `listContacts`, `listGroups`, `send`, recepción en vivo (`receive`) y sincronización de mensajes enviados desde el móvil (`syncMessage.sentMessage`);
  - bloqueo `flock` sobre `~/.local/share/silfo/signal-cli` (`0700`) para impedir doble instancia;
  - metadatos no secretos (ACI y número) en `~/.config/silfo/signal.conf` (`0600`);
  - «Cerrar sesión» borra únicamente los datos locales y **nunca** invoca `deleteAccount`.
- **Normalización de identidades:**
  - el filtro de `receive` acepta tanto el ACI guardado como el número de cuenta (y notificaciones sin campo `account`);
  - chats directos normalizados a `sg_<ACI>` y grupos a `sg_group:<base64>`, manteniendo tabla de alias `sg_<número>` → `sg_<ACI>` desde `listContacts` para evitar chats duplicados en sobres con remitente sellado.
- **Resolución del binario:** búsqueda en `SILFO_SIGNAL_CLI`, `~/.local/share/silfo/bin/signal-cli` o `PATH`, con descarga bajo demanda verificada por SHA-256 si falta.
- **Historial retroactivo e importador de Signal Desktop:** Signal no entrega historial previo a dispositivos recién vinculados y `signal-cli` 0.14 no persiste mensajes en su base de datos. Silfo persiste en su propio almacén SQLCipher todo lo recibido a partir de la vinculación (mostrando «Sin mensajes todavía» en chats sin actividad nueva) e incluye en la **Fase Principal** un importador de Signal Desktop (lectura SQLCipher de solo lectura, mapeo de chats/mensajes/adjuntos, copia autocontenida y deduplicación).

## Riesgos y Preguntas Abiertas

- **WhatsApp y WhatsApp Business:** el principal riesgo combina consumo de RAM (dos sesiones pueden acercarse al techo de 1.500–2.000 MiB) y riesgo de bloqueo de cuentas con clientes no oficiales. Se validará únicamente mediante prototipo medido en Fase Secundaria antes de comprometer su integración definitiva.
- **Discord y Messenger:** diferidos hasta que existan vías oficiales estables que no comprometan la seguridad de las cuentas.
- **Licencia de Silfo:** pendiente de definición formal antes de la primera publicación abierta.
