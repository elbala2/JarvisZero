//! API compatible con OpenAI (`/v1/chat/completions`, con o sin SSE, y `/v1/models`), para clientes que
//! solo saben hablar así (el `OpenAiBrain` de la app, por ejemplo).
//!
//! Es sin estado, como la de OpenAI: cada petición es una conversación nueva de JarvisZero, con los
//! mensajes anteriores como contexto. Aquí no hay forma de preguntar al usuario, así que lo que
//! necesite confirmación se deniega (para eso está el WebSocket), y no hay herramientas del móvil.

use super::{Request, Server, api_error, respond};
use crate::agent::Session;
use crate::engine::{Out, Sink, terminate};
use crate::gate::Ask;
use serde_json::{Value, json};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

/// Nombre del modelo «la lista que toque» (cualquier otro nombre de la lista vale también).
pub const MODEL: &str = "jarvis-zero";

pub fn models(server: &Server) -> Value {
    let chain = crate::local::with_fallback(
        crate::fallback::chain(&server.models()),
        &server.agent.cfg.local,
    );
    let mut ids = vec![MODEL.to_string()];
    ids.extend(chain.iter().map(|c| c.key()));
    json!({"object": "list", "data": ids.iter().map(|id| json!({"id": id, "object": "model", "owned_by": "jarvis-zero"})).collect::<Vec<_>>()})
}

/// El texto de un mensaje (cadena o lista de partes `{type:"text"}`).
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// (instrucciones de sistema, orden): lo anterior a la última orden va como contexto delante.
pub fn split_messages(messages: &[Value]) -> Option<(String, String)> {
    let system = messages
        .iter()
        .filter(|m| m["role"] == "system" || m["role"] == "developer")
        .map(|m| content_text(&m["content"]))
        .collect::<Vec<_>>()
        .join("\n\n");
    let talk: Vec<&Value> = messages
        .iter()
        .filter(|m| m["role"] == "user" || m["role"] == "assistant")
        .collect();
    let last = talk.iter().rposition(|m| m["role"] == "user")?;
    let prompt = content_text(&talk[last]["content"]);
    if prompt.trim().is_empty() {
        return None;
    }
    let before: String = talk[..last]
        .iter()
        .map(|m| {
            format!(
                "[{}] {}\n",
                if m["role"] == "user" {
                    "usuario"
                } else {
                    "asistente"
                },
                content_text(&m["content"])
            )
        })
        .collect();
    let prompt = if before.is_empty() {
        prompt
    } else {
        format!("<conversacion-previa>\n{before}</conversacion-previa>\n\n{prompt}")
    };
    Some((system, prompt))
}

struct HttpSink {
    stream: Mutex<TcpStream>,
    stream_mode: bool,
    started: AtomicBool,
    broken: AtomicBool,
    texts: Mutex<Vec<String>>,
    id: String,
    model: String,
    pid: Arc<AtomicI32>,
    cancelled: Arc<AtomicBool>,
}

impl HttpSink {
    fn chunk(&self, delta: Value, finish: Value) -> Value {
        json!({"id": self.id, "object": "chat.completion.chunk", "created": now(), "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    /// Escribe un evento SSE (y las cabeceras la primera vez). Si el cliente se ha ido, se cancela.
    fn sse(&self, data: &str) {
        let mut s = self.stream.lock().unwrap();
        let mut text = String::new();
        if !self.started.swap(true, Ordering::SeqCst) {
            text.push_str("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n");
            text.push_str(&format!(
                "data: {}\n\n",
                self.chunk(json!({"role": "assistant", "content": ""}), Value::Null)
            ));
        }
        text.push_str(&format!("data: {data}\n\n"));
        if s.write_all(text.as_bytes())
            .and_then(|_| s.flush())
            .is_err()
            && !self.broken.swap(true, Ordering::SeqCst)
        {
            self.cancelled.store(true, Ordering::SeqCst);
            terminate(self.pid.load(Ordering::SeqCst));
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Sink for HttpSink {
    fn emit(&self, out: Out) {
        let Out::Text(t) = out else { return };
        let sep = if self.texts.lock().unwrap().is_empty() {
            ""
        } else {
            "\n\n"
        };
        self.texts.lock().unwrap().push(t.clone());
        if self.stream_mode {
            self.sse(
                &self
                    .chunk(json!({"content": format!("{sep}{t}")}), Value::Null)
                    .to_string(),
            );
        }
    }

    fn ask(&self, ask: &Ask) -> bool {
        eprintln!(
            "jarvis-zero gateway: denegado por HTTP (sin forma de confirmar): {}",
            ask.question
        );
        false
    }
}

pub fn chat(stream: &TcpStream, req: &Request, server: &Server) {
    let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let Some((system, prompt)) = split_messages(&messages) else {
        respond(
            stream,
            400,
            &api_error(
                "falta un mensaje del usuario en «messages»",
                "invalid_request_error",
            ),
        );
        return;
    };
    let model = body["model"].as_str().unwrap_or(MODEL).trim().to_string();
    let mut session = Session::new(server.workspace.clone());
    session.models = server.models();
    if !model.is_empty() && model != MODEL && model != "auto" {
        if crate::fallback::chain(std::slice::from_ref(&model)).is_empty() {
            respond(
                stream,
                404,
                &api_error(&format!("modelo desconocido: {model}"), "model_not_found"),
            );
            return;
        }
        session.models = vec![model.clone()];
    }
    session.system = [server.system_prompt("cliente HTTP"), system]
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let (pid, cancelled) = (
        Arc::new(AtomicI32::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let sink = Arc::new(HttpSink {
        stream: Mutex::new(clone),
        stream_mode: body["stream"] == true,
        started: AtomicBool::new(false),
        broken: AtomicBool::new(false),
        texts: Mutex::default(),
        id: format!("chatcmpl-{}", session.id),
        model: if model.is_empty() {
            MODEL.into()
        } else {
            model
        },
        pid: pid.clone(),
        cancelled: cancelled.clone(),
    });
    let result = server
        .agent
        .prompt(&mut session, &prompt, sink.clone(), &pid, &cancelled);
    let text = sink.texts.lock().unwrap().join("\n\n");
    match result {
        Err(e) if !sink.started.load(Ordering::SeqCst) => {
            let limit = crate::fallback::is_limit(&e);
            respond(
                stream,
                if limit { 429 } else { 503 },
                &api_error(
                    &e,
                    if limit {
                        "rate_limit_exceeded"
                    } else {
                        "server_error"
                    },
                ),
            );
        }
        result if sink.stream_mode => {
            if let Err(e) = result {
                sink.sse(
                    &sink
                        .chunk(json!({"content": format!("\n\nError: {e}")}), Value::Null)
                        .to_string(),
                );
            }
            sink.sse(&sink.chunk(json!({}), json!("stop")).to_string());
            sink.sse("[DONE]");
        }
        _ => respond(
            stream,
            200,
            &json!({"id": sink.id, "object": "chat.completion", "created": now(), "model": sink.model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "jarvis_zero": {"current": session.current, "session": session.id}}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_ultima_orden_con_lo_anterior_como_contexto() {
        let m = vec![
            json!({"role": "system", "content": "Sé breve"}),
            json!({"role": "user", "content": "Hola"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "¡Hola!"}]}),
            json!({"role": "user", "content": "¿Qué hora es?"}),
        ];
        let (system, prompt) = split_messages(&m).unwrap();
        assert_eq!(system, "Sé breve");
        assert!(prompt.starts_with(
            "<conversacion-previa>\n[usuario] Hola\n[asistente] ¡Hola!\n</conversacion-previa>"
        ));
        assert!(prompt.ends_with("¿Qué hora es?"));
        assert_eq!(
            split_messages(&[json!({"role": "user", "content": "solo"})])
                .unwrap()
                .1,
            "solo"
        );
        assert!(split_messages(&[json!({"role": "system", "content": "x"})]).is_none());
    }
}
