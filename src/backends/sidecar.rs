//! Puente JSON-RPC genérico sobre stdin/stdout para procesos auxiliares.
//!
//! Signal se implementa con `signal-cli jsonRpc`, que lee peticiones JSON por líneas
//! en stdin y escribe respuestas y notificaciones por stdout. El mismo contrato sirve
//! para el futuro puente de WhatsApp: el motor solo aporta el binario y los métodos.
//!
//! Puntos que este módulo resuelve por todos los motores:
//! - escritura y lectura en tareas separadas (nunca se bloquean mutuamente);
//! - emparejamiento de respuestas por `id`, no por orden ni por tiempo;
//! - notificaciones (sin `id`) entregadas por un canal aparte;
//! - timeout por petición y fallo controlado si el proceso muere;
//! - `kill_on_drop` para no dejar huérfanos ni zombis.

use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Cliente clonable: permite lanzar peticiones de larga duración (por ejemplo
/// `finishLink`) sin bloquear el bucle que atiende comandos y notificaciones.
#[derive(Clone)]
pub(crate) struct SidecarClient {
    write_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    next_id: Arc<AtomicU64>,
    child: Arc<Mutex<Option<Child>>>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
}

impl SidecarClient {
    /// Envía una petición y espera su respuesta. El `id` es siempre numérico y único.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let mut request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(params) = params {
            request["params"] = params;
        }

        if self.write_tx.send(request.to_string()).is_err() {
            self.pending.lock().await.remove(&id);
            return Err("El proceso auxiliar ya no acepta órdenes.".to_string());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("La conexión con el proceso auxiliar se cerró.".to_string()),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!(
                    "El proceso auxiliar no respondió a «{method}» en {} s.",
                    timeout.as_secs()
                ))
            }
        }
    }

    /// Termina el proceso. Las peticiones pendientes fallan al cerrarse stdout.
    pub(crate) async fn shutdown(&self) {
        // Sacar el hijo del mutex antes de esperar: no se mantiene el candado
        // durante un `await` y una segunda llamada no bloquea.
        let mut slot = self.child.lock().await;
        let Some(mut child) = slot.take() else {
            return;
        };
        let _ = child.start_kill();
        drop(slot);
        let _ = child.wait().await;
    }

    pub(crate) fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .map(|tail| tail.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Proceso en marcha y su receptor de notificaciones.
pub(crate) struct Sidecar {
    pub(crate) client: SidecarClient,
    pub(crate) events: mpsc::UnboundedReceiver<Value>,
}

impl Sidecar {
    /// Arranca el binario y deja listas las tareas de escritura, lectura y stderr.
    pub(crate) async fn spawn(program: &Path, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("No se pudo iniciar {}: {e}", program.display()))?;

        let stdin: ChildStdin = child
            .stdin
            .take()
            .ok_or_else(|| "El proceso auxiliar no expone stdin.".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "El proceso auxiliar no expone stdout.".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "El proceso auxiliar no expone stderr.".to_string())?;

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<Value>();
        let stderr_tail = Arc::new(StdMutex::new(VecDeque::with_capacity(24)));

        // Escritura: una línea JSON por petición.
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = write_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
        });

        // Lectura: respuestas por `id`, notificaciones por el canal de eventos.
        {
            let pending = Arc::clone(&pending);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(id) = value.get("id").and_then(Value::as_u64) {
                        let mut map = pending.lock().await;
                        if let Some(tx) = map.remove(&id) {
                            let result = match value.get("error") {
                                Some(error) => Err(error_message(error)),
                                None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let _ = tx.send(result);
                        }
                    } else if value.get("method").is_some() {
                        let _ = event_tx.send(value);
                    }
                }
                // EOF inesperado: ninguna petición puede quedar colgada.
                let mut map = pending.lock().await;
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(
                        "El proceso auxiliar terminó inesperadamente.".to_string()
                    ));
                }
            });
        }

        // stderr se conserva solo en memoria (últimas líneas) para diagnósticos.
        {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    // Un proceso defectuoso no debe poder inflar la memoria con una
                    // línea gigantesca; solo interesan las primeras señales.
                    let line: String = line.chars().take(512).collect();
                    if let Ok(mut tail) = tail.lock() {
                        if tail.len() == 24 {
                            tail.pop_front();
                        }
                        tail.push_back(line);
                    }
                }
            });
        }

        Ok(Self {
            client: SidecarClient {
                write_tx,
                pending,
                next_id: Arc::new(AtomicU64::new(1)),
                child: Arc::new(Mutex::new(Some(child))),
                stderr_tail,
            },
            events: event_rx,
        })
    }
}

/// Extrae un mensaje legible de un objeto `error` JSON-RPC sin exponer datos internos.
fn error_message(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Error desconocido del proceso auxiliar");
    if code == 0 {
        message.to_string()
    } else {
        format!("{message} (código {code})")
    }
}

#[cfg(test)]
mod tests {
    use super::{Sidecar, error_message};
    use serde_json::json;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn el_error_json_rpc_conserva_codigo_y_mensaje() {
        let text = error_message(&json!({"code": -32602, "message": "Invalid params"}));
        assert!(text.contains("Invalid params"));
        assert!(text.contains("-32602"));
    }

    #[tokio::test]
    async fn empareja_respuestas_por_id_y_entrega_notificaciones() {
        // Proceso falso: responde con el mismo `id` y emite una notificación sin `id`.
        let script = r#"while IFS= read -r line; do
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","method":"receive","params":{"envelope":{}}}\n'
printf '{"jsonrpc":"2.0","id":%s,"result":{"echo":"ok"}}\n' "$id"
done"#;
        let args = vec!["-c".to_string(), script.to_string()];
        let mut sidecar = Sidecar::spawn(Path::new("/bin/sh"), &args)
            .await
            .expect("el proceso falso debe arrancar");

        let response = sidecar
            .client
            .request("ping", None, Duration::from_secs(5))
            .await
            .expect("la respuesta debe llegar");
        assert_eq!(response["echo"], "ok");

        let event = sidecar
            .events
            .recv()
            .await
            .expect("la notificación debe llegar sin `id`");
        assert_eq!(event["method"], "receive");

        sidecar.client.shutdown().await;
    }
}
