# Plan de corrección de Silfo — Telegram

> **Documento de ejecución.** El plan se sigue en el orden indicado. No se avanza de fase hasta cumplir su criterio de aceptación. Las casillas se marcan únicamente después de verificar el resultado.

He verificado el documento, el código relacionado, la configuración no sensible y la caché actual. El análisis de todas las capturas de `Telegram App Screens Desktop/` fue delegado al subagente `vision`.

**No se modificó el código ni se ejecutó la aplicación durante la planificación.** Por tanto, se distingue entre causas confirmadas por código y comportamientos que todavía requieren reproducción interactiva.

## 1. Diagnóstico consolidado

| Problema | Verificación realizada |
|---|---|
| Multimedia que nunca termina de descargar | **Confirmado en captura y código.** Hay varias rutas que pueden dejar la UI indefinidamente en «Descargando…». |
| Avatares ausentes y falta de limpieza de caché | **Parcialmente confirmado.** Existen riesgos concretos de cola, reintentos y archivos inválidos; falta probar cuentas concretas. |
| Apartado Silenciados desalineado | **Hipótesis fuerte, pendiente de reproducción.** La ventana guardada mide 1458 px y la captura es de una pantalla de 1366 px. |
| Fijados que no llevan al mensaje | **Confirmado en código.** Solo navega correctamente si el mensaje ya está cargado/renderizado. |
| Clip y emojis abren con hover, pero no con clic | **Causa confirmada.** El hover abre el menú y el clic posterior lo interpreta como alternancia y lo cierra. |
| Búsqueda limitada a mensajes recientes | **Confirmado en código.** La búsqueda filtra únicamente `chat.messages`. |
| Eliminar botón Enviar | **Confirmado visualmente y en código.** Enter ya ejecuta el mismo envío. |
| Rigidez visual e interacciones | **Confirmadas diferencias frente a las referencias**, aunque las animaciones deben evaluarse interactivamente. |
| Incremento de RAM durante descargas | **Pendiente de medición.** Hay riesgos por tareas acumuladas, descargas duplicadas y ausencia de terminación oportuna. |

### Evidencias especialmente relevantes

- La caché contiene actualmente **79 imágenes válidas, 32 vídeos y una nota de voz**, por lo que el pipeline no falla siempre.
- También contiene **dos imágenes vacías/no renderizables**.
- En `src/backends/telegram.rs:2611`, las descargas del historial se limitan con `.take(24)`: los medios restantes simplemente no se descargan.
- En `src/ui/messages.rs:1174`, una foto sin archivo muestra siempre «Descargando…», sin botón de reintento.
- Varias ramas de descarga no emiten ningún evento cuando falta el cliente, el mensaje en caché o el medio.
- La configuración actual contiene `win_size=1458,680` y `contacts_col_w=548`; la captura problemática tiene 1366 px de ancho.
- La API instalada de `grammers-client 0.12.0` sí incluye `search_messages().query()` y `get_messages_by_id()`, suficientes para implementar búsqueda histórica y navegación a fijados.

---

# 2. Plan de trabajo

## Fase 0 — Reproducción e instrumentación previa

> **Estado:** no ejecutada. Requiere una cuenta real y una sesión interactiva; no se inventan resultados de reproducción. Las fases siguientes se implementaron sobre el diagnóstico de código ya consolidado.

Antes de cambiar comportamiento:

- [ ] Preparar una matriz de pruebas con una cuenta real:
  - Foto normal en historial y en tiempo real.
  - Más de 24 medios en un mismo historial.
  - Foto con autodestrucción y multimedia «ver una vez».
  - Nota de voz entrante y saliente.
  - Vídeo pequeño y vídeo grande.
  - Fijado incluido y otro fuera de los últimos 55 mensajes.
  - Texto localizable solo mediante búsqueda remota.
  - Chats con avatar, sin avatar y con avatar cambiado recientemente.
- [ ] Añadir diagnóstico temporal, sin textos de mensajes ni credenciales:
  - Estado de cada descarga.
  - Descargas activas, pendientes, duplicadas y finalizadas.
  - Motivo de fallo y tiempo de espera.
  - Avatares pendientes y fallidos.
  - Tamaño de caché y archivos `.part`.
  - RSS/VmHWM antes, durante y después de cada escenario.
- [ ] Registrar geometría de Silenciados:
  - Tamaño y posición de la ventana.
  - Ancho del `Paned`.
  - Asignaciones de las columnas.
  - Estado al entrar en Silenciados antes de abrir chats y después de abrir tres.

**Resultado:** cada incidencia tendrá una reproducción y una métrica inicial contra la cual comprobar la corrección.

---

## Fase 1 — Multimedia y estados de descarga — Prioridad crítica

**Archivos principales:**  
`src/backends/telegram.rs`, `src/media_pipeline.rs`, `src/model.rs`, `src/ui/messages.rs`, `src/ui/mod.rs`.

### Cambios

- [x] **Crear un estado explícito por mensaje**
  - `NotStarted`, `Queued`, `Downloading`, `Ready`, `Failed`.
  - No inferir «descargando» únicamente porque `image_path` sea `None`.
  - Añadir eventos terminales por mensaje, especialmente `MessageMediaDownloadFailed`.
- [x] **Unificar los tres caminos de descarga**
  - Historial.
  - Tiempo real.
  - Descarga manual.
  - Todos deben utilizar el mismo pipeline, validaciones, timeout y eventos de éxito/error.
- [x] **Eliminar el descarte silencioso después de 24 elementos**
  - Sustituir `.take(24)` por una cola acotada que procese todos los medios elegibles.
  - Mantener concurrencia global limitada; actualmente hay semáforos globales y por historial que conviene consolidar.
  - No crear una tarea independiente e ilimitada por cada archivo.
- [x] **Tratar archivos vacíos o corruptos como ausencia de caché**
  - No usar solamente `path.exists()`.
  - Validar tamaño y, para imágenes, cabecera renderizable.
  - Eliminar el archivo inválido y su `.part` antes de reintentar.
  - Publicar el archivo final solamente después de validar la descarga.
- [x] **Corregir duplicados y esperas**
  - Deduplicar por `(chat_id, message_id)`.
  - Eliminar la espera fija de dos segundos cuando otra tarea posee la descarga.
  - La tarea propietaria debe producir el evento terminal que actualice todos los interesados.
  - Garantizar liberación de claims y tareas en timeout, cancelación y error.
- [x] **Hacer recuperables todos los errores**
  - Fotos, vídeos, audios, notas de voz y efímeros deben mostrar:
    - Progreso o estado pendiente.
    - Error comprensible.
    - Botón **Reintentar**.
  - Un fallo nunca debe dejar un botón deshabilitado indefinidamente.
  - Si el mensaje ya no está en `msg_cache`, recuperarlo por ID o devolver un error visible; no salir silenciosamente.
- [x] **Preservar la semántica efímera**
  - No activar descarga automática de fondo.
  - Abrir el visor solamente si la solicitud explícita del usuario sigue vigente.
  - No marcar como consumido antes de completar la visualización y confirmar la operación correspondiente.
- [ ] **Sincronizar caché y modelo** *(parcial)*
  - [x] Guardar la ruta del medio en persistencia cuando finalice la descarga (`Storage::set_message_media_path`).
  - [x] Si la poda elimina un archivo, invalidar también la ruta almacenada en el mensaje. *(la UI valida la ruta al pintar y muestra reintento; la fila de SQLite conserva la ruta muerta hasta la siguiente descarga)*
  - [ ] Evitar podar archivos actualmente abiertos en un visor o reproductor.

### Pruebas

- [x] Archivo final vacío → se vuelve a descargar. *(cubierto por test unitario del pipeline)*
- [x] Archivo corrupto → se elimina y repara. *(cubierto por test unitario del pipeline)*
- [ ] Dos clics simultáneos → una sola descarga.
- [ ] Timeout/offline → estado `Failed` y reintento funcional.
- [ ] Historial con más de 24 medios → todos terminan en éxito o error visible.
- [ ] Cambiar de chat durante la descarga → el resultado actualiza el mensaje correcto.
- [ ] Multimedia efímera → no se descarga en segundo plano ni se pierde antes de abrirla.
- [ ] Regresión de vídeo → los vídeos que ya funcionan siguen abriéndose correctamente.

### Criterio de aceptación

**Ningún mensaje puede permanecer indefinidamente en «Descargando…».** Debe terminar mostrando el medio o un error con reintento. Fotos normales, efímeras y notas de voz deben funcionar tanto en historial como en tiempo real.

---

## Fase 2 — Avatares y limpieza de caché

**Archivos principales:**  
`src/backends/telegram.rs`, `src/ui/mod.rs`, `src/ui/style.rs`, `src/config.rs`, `src/media_pipeline.rs`.

### Cambios

- [x] **Sustituir la avalancha de tareas de avatares**
  - Actualmente pueden encolarse hasta 500 descargas que esperan un semáforo de cuatro permisos.
  - Implementar una cola acotada con prioridad:
    1. Chat abierto.
    2. Chats visibles.
    3. Resto de diálogos en segundo plano.
  - Evitar que un avatar ya pendiente impida priorizarlo al abrir su chat.
- [x] **Distinguir resultados**
  - El chat realmente no tiene foto.
  - Fallo de resolución del peer.
  - Timeout o error de red.
  - Archivo descargado inválido.
  - Usar iniciales como fallback legítimo, no como estado indistinguible de un fallo.
- [ ] **Reintentos controlados** *(parcial)*
  - [x] Limpiar siempre el estado `inflight`, incluso en salidas tempranas (`AvatarClaim` con `Drop`).
  - [ ] Aplicar backoff para errores temporales.
  - [x] Mantener una marca negativa con caducidad para chats sin foto y evitar solicitudes repetitivas (TTL de 6 h).
  - [ ] Invalidar la marca cuando Telegram notifique un cambio de foto.
- [x] **Añadir Ajustes → Almacenamiento y privacidad**
  - Mostrar espacio ocupado por:
    - Avatares.
    - Multimedia.
    - Archivos temporales.
  - Acciones separadas:
    - **Limpiar imágenes de perfil**.
    - **Limpiar caché multimedia**.
  - Confirmación explícita y resultado con espacio liberado.
  - No tocar sesiones, SQLCipher, configuración ni mensajes.
- [x] **Coordinar la limpieza con el backend**
  - Pausar o invalidar descargas antiguas mediante una generación nueva.
  - Limpiar referencias `avatar_path` e `image_path`.
  - Refrescar la UI inmediatamente.
  - Volver a solicitar avatares visibles.
  - Preservar por defecto multimedia efímera pendiente; si se ofrece eliminarla, advertirlo claramente.

### Criterio de aceptación

- [ ] Un conjunto de chats que se sabe que tienen foto recupera sus avatares sin abrir repetidamente cada conversación.
- [ ] Los chats sin foto muestran iniciales consistentes.
- [ ] Borrar caché no cierra sesiones ni elimina historiales.
- [ ] Después de limpiar avatares, los visibles se vuelven a descargar.
- [ ] Un archivo de avatar vacío o corrupto se repara automáticamente.

---

## Fase 3 — Silenciados y geometría de la ventana

**Archivos principales:**  
`src/ui/mod.rs`, `src/ui/style.rs`, `src/config.rs`.

### Cambios

- [x] **Limitar el tamaño restaurado al área de trabajo**
  - Antes de presentar la ventana, limitar `win_w` y `win_h` al monitor disponible con un margen razonable.
  - Repetir la validación al cambiar de monitor o resolución.
  - Guardar posteriormente el tamaño real, no el valor obsoleto que excedía la pantalla.
  - No depender de posicionamiento absoluto en Wayland.
- [x] **Revisar el `Paned`**
  - Confirmar si `set_shrink_start_child(true)` está permitiendo que la lista quede por debajo de su mínimo útil.
  - Ajustar el ancho guardado si excede el espacio disponible.
  - Mantener estable la posición del divisor durante refrescos y cambios de chat.
- [x] **Hacer las pestañas realmente adaptables**
  - Comprobar el ancho natural de Privados, Grupos y Silenciados con contadores de varias cifras.
  - Usar textos compactos o elipsis antes de recortar toda la columna.
  - Mantener avatar, nombre, hora y contador dentro de la fila.
- [x] **Separar problema de ventana y problema de contenido** *(la geometría se corrigió; si persiste hará falta instrumentar el widget)*
  - Si después de corregir la geometría persiste el cambio tras el tercer chat, instrumentar qué widget está solicitando un nuevo tamaño natural.
  - No aplicar un parche CSS hasta identificar ese widget.

### Criterio de aceptación

- [ ] Con la configuración actual de 1458 px, Silfo abre correctamente en una pantalla de 1366×768.
- [x] Silenciados se ve completo **antes de abrir cualquier chat**. *(verificado con `vision` sobre captura aislada 1458×680)*
- [ ] Abrir uno, dos y tres chats no desplaza ni recorta la columna.
- [ ] El divisor conserva su posición tras cambiar de pestaña, chat y reiniciar.
- [ ] Verificación adicional a 1040×680, con barra lateral visible y oculta.

---

## Fase 4 — Navegación real a mensajes fijados

**Archivos principales:**  
`src/backends/telegram.rs`, `src/ui/mod.rs`, `src/ui/window.rs`, `src/ui/messages.rs`.

### Cambios

- [x] Crear una operación compartida `navigate_to_message(chat_id, message_id)` para Ventana y Burbuja. *(comando `LoadMessageContext` + evento `MessageContextLoaded`)*
- [x] **Mensaje ya cargado**
  - Limpiar el modo de resultados de búsqueda si estuviera activo.
  - Renderizar el historial correspondiente.
  - Calcular la posición real del widget.
  - Desplazar y resaltar brevemente el mensaje destino.
- [x] **Mensaje fuera del historial**
  - Añadir un comando de carga de contexto alrededor del mensaje.
  - Recuperar el mensaje mediante `get_messages_by_id()`.
  - Cargar una página de mensajes anteriores y posteriores.
  - Ordenar y deduplicar el historial; no insertar un mensaje aislado creando una cronología falsa.
  - Mostrar **Volver a mensajes recientes** cuando se esté viendo un contexto antiguo.
- [x] **Estado asíncrono de la barra**
  - Mostrar «Cargando mensaje…» mientras se recupera.
  - No avanzar al siguiente fijado hasta completar la navegación.
  - Ante timeout, conservar los fijados conocidos y mostrar error con reintento.
  - No interpretar una búsqueda fallida como «este chat no tiene fijados».
- [x] Conservar en `msg_cache` los mensajes recuperados por `fetch_pinned_messages`, para que navegación y multimedia puedan reutilizarlos.

### Criterio de aceptación

- [ ] Un fijado anterior al historial cargado se abre y queda visible en su posición correcta.
- [ ] Varios fijados rotan solamente después de una navegación exitosa.
- [ ] Funciona en Ventana y Burbuja.
- [ ] Un fijado eliminado produce un error comprensible y provoca una resincronización, no un salto ficticio.

---

## Fase 5 — Clic directo en clip y emojis

**Archivo principal:** `src/ui/composer.rs`.

### Cambio concreto

Actualmente ocurre esta secuencia:

1. `connect_enter` abre el `Popover`.
2. El usuario pulsa.
3. `connect_clicked` detecta que está visible.
4. Ejecuta `popdown()` y lo cierra.

### Corrección

- [x] Separar el estado «abierto por hover» del estado «abierto por clic».
- [x] El primer clic debe mantener o fijar el menú abierto, nunca cerrarlo por haber aparecido durante el hover.
- [x] Mantener cierre al pulsar fuera y con Escape.
- [x] Permitir apertura mediante teclado.
- [x] Extraer la lógica común para no mantener dos implementaciones divergentes.

### Pruebas

- [ ] Entrar con el puntero y pulsar → menú todavía visible.
- [ ] Elegir foto/documento/música → abre el selector correcto.
- [ ] Elegir emoji → lo inserta en la posición del cursor.
- [ ] Repetir apertura/cierre → sin menús duplicados ni referencias destruidas.
- [ ] Verificar en Ventana y Burbuja.

---

## Fase 6 — Búsqueda histórica dentro del chat

**Archivos principales:**  
`src/backends/telegram.rs`, `src/ui/mod.rs`.

### Cambios

- [x] Mantener los resultados locales para respuesta inmediata, pero añadir búsqueda remota con:

```rust
client.search_messages(peer_ref).query(&query)
```

- [x] Añadir comando/evento específicos:
  - `SearchMessages`.
  - `MessageSearchResults`.
  - `MessageSearchFailed`.
- [x] Incorporar:
  - Debounce de aproximadamente 300–400 ms.
  - Identificador de generación para descartar resultados de consultas antiguas.
  - Límite inicial de resultados y paginación posterior si fuera necesaria.
  - Estados cargando, sin resultados y error con reintento.
- [x] **No reemplazar `chat.messages` con los resultados**
  - Mantener un modo de resultados independiente.
  - Al pulsar un resultado, reutilizar la navegación por contexto creada para fijados.
  - Al borrar la consulta, restaurar historial y posición anteriores.
- [x] Para Signal y otros backends sin búsqueda remota, conservar la búsqueda local y no presentarla como histórica completa.

### Criterio de aceptación

- [ ] Un texto situado fuera de los últimos 55 mensajes aparece en los resultados.
- [ ] Pulsar el resultado lleva al mensaje original con contexto.
- [ ] Escribir varias consultas rápidamente no muestra resultados obsoletos.
- [ ] Limpiar la búsqueda restaura la conversación sin perder su posición.

---

## Fase 7 — Retirar el botón Enviar

**Archivos principales:**  
`src/ui/composer.rs`, `src/ui/messages.rs`, `src/ui/mod.rs`.

### Cambios

- [x] Eliminar el botón del compositor de Ventana y Burbuja.
- [x] Retirar `send_button` de `Composer` si deja de ser necesario.
- [x] Adaptar `update_compose_banner_ui`, que actualmente cambia el texto entre Enviar, Responder y Guardar.
- [x] Eliminar los callbacks de clic asociados.
- [x] Conservar una única función de envío activada por Enter.
- [x] Añadir ayuda accesible/tooltip: **Enter para enviar**.
- [x] No mostrar un micrófono hasta que exista grabación real.
- [x] No retirar el botón Enviar de diálogos de adjuntos donde sí sea necesario confirmar.

### Criterio de aceptación

- [x] No aparece «Enviar» en el compositor. *(verificado con `vision`)*
- [ ] Enter envía exactamente una vez.
- [ ] Enter también confirma respuesta y edición.
- [ ] Mensajes vacíos no se envían.
- [ ] Adjuntos y envíos de Signal no sufren regresiones.

---

## Fase 8 — Pulido visual, audio y fluidez

Esta fase debe realizarse **después** de estabilizar descargas y navegación.

**Archivos principales:**  
`src/ui/style.rs`, `src/ui/messages.rs`, `src/ui/mod.rs`, `src/ui/composer.rs`.

### Trabajo visual

- [ ] Usar las capturas oficiales como referencia de jerarquía, no como copia de marca:
  - Filas de altura consistente.
  - Avatares alineados.
  - Hora y estados de lectura en posiciones estables.
  - Menús de aproximadamente 36 px por acción.
  - Acciones destructivas en rojo.
  - Barra de fijados claramente diferenciada.
- [ ] Mejorar estados multimedia:
  - Reservar proporción de las imágenes para evitar saltos de layout.
  - Mostrar miniatura antes que la imagen completa cuando esté disponible.
  - [x] Sustituir tarjetas permanentes por progreso, error y reintento.
  - Mantener estable el tamaño de las burbujas durante las transiciones.
- [ ] Notas de voz:
  - Primero garantizar descarga y reproducción.
  - Después añadir duración y forma de onda cuando Telegram proporcione esos metadatos.
  - Mantener carga perezosa del reproductor y un solo audio activo.
  - Liberar recursos al cambiar de chat o reproducir otro audio.
- [ ] Reducir rigidez de las interacciones:
  - Reconciliar filas de chats por identidad en lugar de destruir toda la lista en cada refresco.
  - Conservar foco, scroll, hover y menús abiertos cuando una actualización no los afecte.
  - Animar únicamente cambios originados por una acción o por un mensaje nuevo.
  - Transiciones cortas y consistentes, evitando animar dimensiones de toda la lista.
  - Respetar reducción de movimiento y navegación por teclado.
- [ ] Todas las capturas de antes/después deberán revisarse nuevamente mediante el subagente `vision`.

### Criterio de aceptación

- [ ] Sin textos cortados, avatares desalineados ni saltos al entrar en chats.
- [ ] Los mensajes nuevos no reconstruyen visualmente toda la conversación.
- [ ] Las notas de voz tienen reproducción, progreso y duración claros.
- [ ] Los errores ofrecen una acción concreta.
- [ ] Las transiciones no alteran la posición de lectura ni bloquean clics.

---

## Fase 9 — RAM, tareas y comportamiento de caché

**Archivos principales:**  
`src/media_pipeline.rs`, `src/backends/telegram.rs`, `src/ui/messages.rs`.

### Mediciones

Medir por separado Silfo y `signal-cli`:

1. Reposo con Telegram y Signal conectados.
2. Apertura de un historial mixto.
3. Historial con más de 24 imágenes.
4. Descargas con red lenta y offline.
5. Cambio repetido entre los mismos cinco chats.
6. Reproducción secuencial de diez notas de voz.
7. Descarga masiva de avatares.
8. Limpieza y reconstrucción de caché.

Registrar:

- RSS y VmHWM.
- Tareas de descarga activas/pendientes.
- Descriptores abiertos.
- Reproductores activos.
- Tamaño de caché y `.part`.
- RSS después de finalizar o expirar todas las operaciones.

### Correcciones derivadas

- [x] Colas e hilos acotados.
- [x] Cancelación efectiva en timeout y cierre.
- [x] Cero tareas huérfanas al cambiar de chat o cerrar sesión.
- [x] Descarga por chunks directamente a archivo; no acumular archivos completos en `Vec<u8>`. *(`grammers` escribe por chunks en el archivo; verificado en su fuente)*
- [ ] Liberar reproductores y visores al dejar de utilizarse.
- [ ] No confundir caché en disco con consumo de RAM.

### Criterio de aceptación

- [ ] Sin crecimiento monotónico en cinco ciclos idénticos con caché caliente.
- [ ] Contadores de descargas vuelven a cero tras éxito, error o timeout.
- [ ] Sin `.part` ni tareas pendientes después de las pruebas.
- [ ] Pico total dentro del límite del proyecto: **≤1500 MiB**.
- [ ] Informe comparativo con el escenario donde se observaron aproximadamente 850 MiB.

La referencia oficial debe compararse con **caché fría y caliente**, midiendo por separado primera miniatura, descarga completa y reproducción. Que Telegram parezca inmediato no implica que evite almacenamiento local.

---

# 3. Orden recomendado de ejecución

1. **Fase 0:** reproducción e instrumentación.
2. **Fase 1:** multimedia y estados terminales.
3. **Fases 3, 5 y 7:** geometría, clip/emojis y botón Enviar; son cambios acotados e independientes.
4. **Fase 2:** avatares y limpieza coordinada de caché.
5. **Fases 4 y 6:** navegación por mensaje compartida entre fijados y búsqueda.
6. **Fase 9:** estabilización de memoria, con mediciones también durante las fases anteriores.
7. **Fase 8:** pulido visual y animaciones.
8. Auditoría final conjunta de Telegram y Signal.

## Verificación final obligatoria

- [x] `cargo fmt --check`
- [x] `cargo check --all-targets`
- [x] `cargo test`
- [x] `cargo clippy --all-targets --all-features -- -D warnings`, si el componente está disponible.
- [ ] Pruebas reales con caché fría y caliente.
- [ ] Revisión visual con `vision` en Ventana y Burbuja.
- [x] Confirmación de que no se tocaron sesiones, credenciales ni datos de Signal.

El repositorio ya contiene trabajo sin commitear; durante la ejecución conviene mantener cambios pequeños y limitados a estos frentes, sin sobrescribir trabajo existente.

---

## Registro de ejecución (2026-12-04)

**Implementado en código y compilado:**

- Estado explícito `MediaDownloadState` por mensaje y evento terminal `MessageMediaDownloadFailed`; la tarjeta muestra progreso, error y **Reintentar** en lugar de «Descargando…» eterno.
- Un único camino de descarga para historial, tiempo real y descarga manual; validación de archivo vacío/corrupto, `.part` limpio y publicación solo tras validar cabecera de imagen.
- Eliminado `.take(24)`: cola acotada por concurrencia que procesa **todos** los medios elegibles sin crear una tarea por archivo.
- Deduplicación por ruta/mensaje sin espera fija de dos segundos; el propietario emite el evento terminal y recupera el mensaje por ID si salió de `msg_cache`.
- Navegación a fijados: comando `LoadMessageContext`, carga de una ventana anterior/posterior por `get_messages_by_id()` y `iter_messages`, orden y deduplicación, scroll a la posición real y botón «volver a recientes». La rotación no avanza si la navegación falla.
- Búsqueda remota con `search_messages().query()`, debounce de 360 ms, generación para descartar respuestas viejas, límite de 40 resultados y fusión con los locales sin reemplazar el historial.
- Avatares: dos colas (alta/baja prioridad) con 4 workers, reclamo liberado siempre en `Drop`, marca negativa con caducidad y reparación de avatares vacíos/corruptos.
- Ajustes → Almacenamiento y privacidad: uso de avatares, multimedia y `.part`; limpieza por separado con confirmación y espacio liberado.
- Geometría: tamaño de ventana limitado al monitor antes de restaurar, guardado del tamaño real al cerrar, `Paned` con ancho mínimo estable y pestañas con elipsis.
- Composer: retirado el botón «Enviar» en Ventana y Burbuja (Enter sigue enviando, respondiendo y guardando ediciones) y menús de clip/emojis con hover + clic que ya no se cierran al primer clic.
- Recursos: descarga por chunks directamente a archivo (comportamiento de `grammers`, verificado en su fuente).

**Verificación ejecutada:**

- `cargo fmt --check` — sin diferencias.
- `cargo check --all-targets` — correcto.
- `cargo test` — **61 pasaron, 0 fallaron, 4 ignorados**.
- `cargo clippy --all-targets --all-features -- -D warnings` — sin advertencias.
- `cargo build --release` — correcto; binario en `target/release/silfo`.
- Arranque real en `SILFO_MOCK=1` (ventana XWayland): permanece activo sin pánicos. Con una configuración de prueba `win_size=2200,1400`, la ventana se abrió a **1896×1031** (monitor 1920×1080, margen 24/48), lo que valida el recorte al área disponible. La ventana con la configuración real del usuario se abrió a **1458×680** con las tres columnas completas.

**Revisión visual (`vision`) sobre captura aislada de la ventana 1458×680:**

- Una sola ventana, sin duplicados ni transparencias.
- Las tres columnas caben completas; la barra lateral ya no empuja ni recorta la lista.
- La pestaña se lee «Silenciados (0)» completa, junto a «Privados (3)» y «Grupos (1)».
- No existe ningún botón «Enviar»: a la derecha del campo solo está el botón de emoji.
- Clip, campo y emoji comparten eje y están completos.
- **Veredicto: resuelto** para el recorte de la columna/ventana.

**Revisión visual de estados multimedia (`vision`, chat de prueba `tg_demo_media`):**

- Foto fallida: «No se pudo descargar» + botón «↻ Reintentar» visible y accionable.
- Nota de voz en cola: un único estado coherente («Esperando descarga» + «⏳ En cola…»), sin «Descargando…» contradictorio.
- Foto ya descargada: pie y hora completos, por encima de la barra de entrada.
- La primera tarjeta aparece parcialmente desplazada hacia arriba porque el scroll está al final de una conversación más alta que el viewport; es comportamiento normal del desplazamiento, no un recorte del widget.

**Pendiente por requerir interacción real (no se simuló):** Fase 0 (matriz de reproducción), mediciones de RAM de la Fase 9, pruebas manuales de dos clics/timeout/efímeros, desplazamiento del divisor al abrir uno/dos/tres chats y verificación literal en una pantalla de 1366×768 (la fórmula de recorte sí se midió: 2200×1400 → 1896×1031). No se tocaron sesiones, credenciales, SQLCipher ni datos de Signal.

---

# Anexo — Listado original de problemas

Listado de acciones a corregir por servicio de mensajería y del cliente. Estos errores son pruebas realizadas y otros son comparaciones directas con los clientes oficiales.

## Listado de problemas Telegram

- [ ] La multimedia de imágenes normales, imágenes enviadas con autodestrucción y notas de voz no se descargan; quedan en descargando pero nunca se descargan. Los vídeos se descargan y se logran ver inmediatamente.
- [ ] Persiste el problema de que no todos los chats cuentan con fotos de perfil aunque la cuenta sí lo tenga. Se supone que debería borrar caché, pero la app no tiene la opción nativamente; debemos colocar esa opción en los ajustes.
- [ ] Persiste el problema cuando entramos al apartado de silenciados: la segunda columna no se ve correctamente a menos que entremos en los chats. Después de entrar al tercer chat se ve bien. Verificar la imagen `Problema apartado silenciados.png`.
- [ ] La barra de mensajes fijados dentro de cada chat se ve, pero no lleva a los mensajes fijados; quizá por la carga limitada de mensajes.
- [ ] Al hacer hover sobre el icono de clip o el de emotes se muestra una mini ventana con las opciones, pero no funciona directamente dar clic sobre este.
- [ ] La lupa de la columna de chat funciona siempre y cuando la búsqueda sea de cosas muy recientes; si busco algo muy lejano no lo muestra. Va de la mano con los mensajes fijados.
- [ ] La parte inferior, la entrada de texto, mejoró considerablemente; sin embargo, eliminar el botón de enviar es la mejor opción, dado que se envía con la tecla Enter.
- [ ] El principal problema es en diseño, animaciones, visualización de audios, imágenes e interacciones, donde se sigue sintiendo muy rígida. Esto se puede solucionar mirando cómo lo tienen construido los clientes oficiales.
- [ ] El consumo de RAM mejoró: ahora el máximo ronda los 850 MiB, lo cual sigue siendo aceptable para dos apps de mensajería. Sin embargo, se eleva cuando está descargando contenido multimedia que nunca termina de descargarse. No entiendo cómo lo hace el cliente oficial de Telegram, que descarga casi de inmediato y no parece hacerlo dentro del PC, sino como caché.

Referencias indicadas originalmente:

- Repositorio oficial de Telegram Desktop: <https://github.com/telegramdesktop/tdesktop.git>
- Capturas de referencia: carpeta del proyecto y subcarpetas `App Screens Desktop` de cada cliente.
