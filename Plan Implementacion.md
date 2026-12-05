# Silfo — Plan de Implementación

## Estrategia de Trabajo

El objetivo de la **Fase Principal** es dejar **Telegram y Signal funcionales al 90 % o más** (incluyendo el importador de historial desde Signal Desktop). La **Fase 2** se reserva para **WhatsApp y WhatsApp Business**, y los servicios restantes quedan diferidos.

Para trabajar limpio con OpenCode (**Gemini 4 Argon** en `Plan` → **DeepSeek** en `Build`), la Fase Principal sigue esta lógica: **núcleo y almacén → base funcional de interfaz sobre `MockBackend` → integración completa de Telegram y Signal → pulido visual de frontend y auditoría final**. Los detalles estéticos (animaciones, tipografía, *liquid glass*) se hacen al cierre de cada fase, nunca antes de validar los motores reales.

Cada paso solo se marca como completado cuando cumple su **criterio de hecho** (`cargo check` y pruebas limpias).

## Fase Principal (Telegram y Signal ≥ 90 %)

### 1. Estructura del proyecto y contrato de motores independientes
- Crear la estructura modular del crate `silfo` (`src/backends/mod.rs`, `src/backends/mock.rs`, `src/error.rs`, `src/config.rs`, `src/ui/`).
- Definir el `trait Backend`, identificadores opacos (`ChatId`, `MessageId`), `BackendCapabilities`, `BackendCommand`, `BackendEvent` y catálogo de errores compartidos.
- **Criterio de hecho:** `cargo check` y tests unitarios de `mock.rs` pasando sin advertencias críticas.

### 2. Almacén persistente independiente por servicio
- Implementar `src/storage/` con una base de datos aislada por servicio usando **SQLCipher + Keyring** (con *fallback* documentado).
- Cubrir tablas base para chats, mensajes, estado de lectura, alias de identidad y referencias a caché multimedia.
- **Criterio de hecho:** pruebas automatizadas de lectura, escritura, actualización y aislamiento entre almacenes simulados (`telegram` y `signal`).

### 3. Base estructural del frontend y pantallas de arranque
- Preparar el esqueleto visual en GTK4 (sin entrar todavía en pulido fino de animaciones) con la pantalla de **Bienvenida** y la pantalla de **Servicios** para el primer inicio.
- **Criterio de hecho:** navegación funcional Bienvenida → Servicios → Ventana Principal sin bloqueos del hilo GTK4.

### 4. Íconos de marca embebidos
- Integrar los recursos gráficos de Silfo y de cada servicio de mensajería embebidos en el binario.
- **Criterio de hecho:** los íconos cargan correctamente en barra lateral, pestañas, encabezados y burbujas sin depender de rutas absolutas externas.

### 5. Modo Ventana funcional (3 columnas)
- Construir la estructura funcional de las 3 columnas definidas en [[Hoja del proyecto]]: barra lateral de servicios, lista de chats con ancho ajustable y persistente (`gtk4::Paned`), buscador, categorías dinámicas según capacidades y área de conversación con sus 4 divisiones horizontales.
- **Criterio de hecho:** el ancho de la columna 2 y tamaño de ventana persisten tras reiniciar y nunca se desajustan al cambiar de chat o pestaña.

### 6. Modo Burbujas funcional (`gtk4-layer-shell`)
- Implementar la superficie flotante en capa `overlay`: burbuja maestra, tira de burbujas, panel compacto (Columna 3), arrastre con persistencia, colisión con bordes multimonitor, orientaciones vertical/horizontal, redimensionado y respeto a pantalla completa.
- **Criterio de hecho:** cambio limpio Ventana ↔ Burbujas sin tirones de layout y persistencia intacta de posición y tamaño.

### 7. Validación funcional integral sobre `MockBackend`
- Probar con chats simulados todos los flujos declarados en `BackendCapabilities`: envío/recepción en vivo, lectura bidireccional, respuestas citadas, edición, borrado, reacciones bajo demanda, gestión de chats (archivar, silenciar, marcar no leído, vaciar, eliminar) y renderizado de imágenes, álbumes, enlaces, documentos, stickers, GIFs, audio/notas de voz y video.
- **Criterio de hecho:** Ventana y Burbujas operan de extremo a extremo sin red y manejan estados vacíos o errores sin cerrar la app.

### 8. Integración completa del motor de Telegram (`src/backends/telegram.rs`)
- Implementar `Backend` sobre `grammers-client` con autenticación por QR + 2FA, inyección de credenciales de app en compilación, sesión aislada en disco, descarga bajo demanda de avatares/media, sincronización real de lectura (`read_inbox`/`read_outbox`) y acciones completas de mensajes y chats.
- **Criterio de hecho:** vinculación por QR operativa, sincronización en tiempo real con el móvil y consumo de RAM dentro de presupuesto.

### 9. Integración completa del motor de Signal (`sidecar.rs`, `signal.rs` e importador de Signal Desktop)
- Implementar el puente genérico `src/backends/sidecar.rs` (JSON-RPC sobre `stdin`/`stdout` con `tokio::process`, `kill_on_drop`, emparejamiento por `id`, timeouts y detección de caída/actualización).
- Implementar `src/backends/signal.rs`: `startLink`/`finishLink` por QR, `listAccounts`, `listContacts`, `listGroups`, `send`, `receive`, `syncMessage.sentMessage`, `flock`, normalización ACI/número y persistencia en su almacén SQLCipher.
- Implementar el **importador de Signal Desktop** dentro de esta fase: lectura SQLCipher de solo lectura de la base local de Signal Desktop, mapeo de chats/mensajes/adjuntos, copia autocontenida y deduplicación en el almacén de Signal de Silfo.
- **Criterio de hecho:** Signal vinculado por QR, historial previo importado sin duplicados, mensajería en vivo sincronizada con el móvil y caídas simuladas de `signal-cli` aisladas sin afectar Telegram ni la UI.

### 10. Pulido visual de frontend y experiencia de usuario (Cierre visual Fase Principal)
- Ahora con Telegram y Signal reales operando al 90 %+, refinar el frontend según [[Hoja del proyecto]]: estética Material 3 + *liquid glass*, tipografía, espaciados, animaciones fluidas, estados de carga, atajos de teclado y coherencia visual entre Modo Ventana y Modo Burbujas.
- **Criterio de hecho:** revisión visual completa en KDE Plasma Wayland sin desbordamientos, tirones ni warnings repetitivos de GTK en consola.

### 11. Auditoría de seguridad, rendimiento y estabilización
- Auditar permisos (`0600`/`0700`), ausencia de secretos en logs/repo, consumo de RAM en sesiones prolongadas (meta: **≤ 1.500 MiB** con Telegram + Signal activos), fugas de tareas `tokio` y cierre limpio de subprocesos.
- **Criterio de hecho:** `cargo clippy` limpio, RAM medida dentro de la meta y aprobación para pasar a la Fase 2.

## Fase 2 (WhatsApp y WhatsApp Business)

Solo inicia tras aprobar el paso 11 de la Fase Principal:

1. **Prototipo y medición de memoria:** evaluar en aislado WebKitGTK oculta vs. puente sobre `sidecar.rs` con una y dos sesiones (WhatsApp + WhatsApp Business), validando estabilidad, seguridad de cuenta y que el conjunto total no supere el margen máximo de **1.500–2.000 MiB**.
2. **Integración funcional de WhatsApp y WhatsApp Business:** implementar su `Backend` y almacén SQLCipher aislado siguiendo el mismo contrato.
3. **Pulido visual y cierre de Fase 2:** adaptar detalles de UI específicos de WhatsApp (estados, comunidades, notas de voz) y repetir auditoría de memoria y estabilidad.

## Fase Posterior (Servicios diferidos y distribución)

1. **Evaluación de Discord y Messenger:** seguimiento del cliente oficial de Discord en Rust y reevaluación de Messenger solo si surge una vía oficial estable.
2. **Empaquetado y distribución:** entrada `.desktop`, empaquetado para Fedora/Nobara (RPM / Flatpak) y automatización de releases.
