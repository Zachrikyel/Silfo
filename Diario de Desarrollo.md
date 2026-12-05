# Diario de Desarrollo

Registro compacto por sesiones. Fase Principal (Telegram + Signal) técnicamente cerrada; queda pulido fino.

## Estado actual

- **Última actualización:** 2026-12-03 18:55
- **Fase:** Principal — **A y B cerradas**. Siguiente: pulido de detalles y validación final.
- **Compilación:** `cargo check --all-targets` sin warnings · `cargo clippy --all-targets --all-features -- -D warnings` **0 warnings** · `cargo fmt --check` OK · `cargo test` **48 OK + 4 ignorados OK**.
- **RAM:** ~150 MiB en reposo; **600–800 MiB** con Telegram + Signal en uso (meta ≤ 1.500 MiB).
- **Procesos:** al cerrar Silfo muere también `signal-cli`; matar `signal-cli` no tumba la app y el sidecar se reinicia.
- **Permisos:** directorios `700`, `storage.sqlite` y sus `-wal`/`-shm` `600`.
- **Credenciales:** embebidas al compilar con `SILFO_TG_API_ID/HASH`; repo, `silfo.conf` y logs de shell sin secretos.

## Fase A (cerrada)

- **A1:** `ChatId`/`MessageId` opacos; fin del mapa `i32` de Signal; rutas por servicio; credenciales fuera de `silfo.conf`.
- **A2:** `main.rs` mínimo; UI en `src/ui/{style,auth,messages,window,bubbles,demo}.rs`.
- **A3:** `src/storage/` SQLCipher + Keyring por servicio; `chats`, `messages`, `identity_aliases`, `app_state`; migraciones v2 (`author_id`) y v3 (`pinned`).
- **A4:** Signal persistente, historial, citas, reacciones, borrado remoto, adjuntos e importador de Signal Desktop (79 chats / 6.632 mensajes validados en lectura).

## Fase B (cerrada)

- **B1:** columna 1 colapsable persistente; chats fijados (local + Telegram oficial); búsqueda en chat; paginación de 20 mensajes; emojis; adjuntos Telegram/Signal.
- **B2:** `SILFO_MOCK=1` con texto, citas, edición, reacciones, fotos, álbum, sticker, audio y vídeo sin red.
- **B3:** transiciones Material 3 básicas y ajustes visuales.
- **B4:** clippy limpio, permisos, RAM, cierre de subprocesos y aislamiento verificados.

## Nuevo plan de trabajo (pulido)

### P0 — Errores funcionales reportados
1. **Miniatura en respuestas a imágenes:** si el mensaje citado tiene foto, mostrar la imagen en la cita (hoy solo texto). Aplica a Ventana y Burbujas.
2. **Modo Ventana como motor principal:** revisar carga de historial, envío, scroll y búsqueda con la paginación de 20; corregir cualquier regresión antes de tocar burbujas.
3. **Fijados desde la app oficial:** Telegram ya lee `dialog.pinned`; verificar tras reiniciar. Investigar si `signal-cli` expone fijados; si no, documentar y mantener el fijado local.

### P1 — Funciones incompletas
4. **Notas de voz salientes** (grabación y envío) en Telegram/Signal.
5. **Barra de mensajes fijados** en Columna 3 cuando el servicio los exponga.
6. **Reacciones/citas sobre imágenes** en Telegram y Signal (incluye `quoteAttachment` en Signal).

### P2 — Calidad visual y técnica
7. **Warnings GTK** repetitivos (`GtkGizmo slider`) en Wayland: aislar si vienen del tema o de la UI.
8. **Revisión visual completa** Ventana/Burbujas: espaciados, estados de carga, tipografía.
9. **Caché multimedia:** política de limpieza y tamaños por servicio.

### P3 — Cierre
10. Repetir auditoría (clippy, RAM 10–15 min, permisos, cierre/aislamiento).
11. Actualizar este diario y autorizar Fase 2 (WhatsApp).

## Historial

### 2026-12-03 — Fases A y B
- **A1–A4:** núcleo, UI modular, almacén cifrado, Signal/importador. `cargo test` 48 OK.
- **B1–B3:** colapsar barra, fijados, búsqueda, paginación 20, emojis, adjuntos, modo demo, transiciones.
- **B4:** clippy `-D warnings` limpio; RAM 600–800 MiB; cierre limpio de `signal-cli`; aislamiento verificado tras `pkill signal-cli`.
- **Pendiente:** miniatura en respuestas a imágenes, validación de fijados oficiales, notas de voz y pulido visual.
