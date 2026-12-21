//! `jarvis-zero acp`: JarvisZero como agente ACP (Agent Client Protocol, JSON-RPC por stdio). Lo
//! puede usar Jarvis o cualquier cliente ACP (Zed, por ejemplo).
//!
//! Extensiones en `_meta.jarvisZero` de `session/new` y `session/load`:
//! - `models`: lista de modelos por prioridad para esa sesión («claude:opus», «codex»…).
//! - `systemPrompt`: instrucciones de sistema para esa sesión.
//!
//! Los avisos de JarvisZero (cambio de modelo) llegan como `agent_message_chunk` con
//! `_meta.jarvisZero.notice = true`; cada mensaje completo del modelo, como un `agent_message_chunk`
//! con `_meta.jarvisZero.message = true` (los clientes normales simplemente los concatenan). Cada
//! `tool_call` lleva el nombre original en `_meta.jarvisZero.tool`, y la respuesta a
//! `session/prompt`, el modelo que lleva la conversación (`current`) y su identificador en ese
//! programa (`backendSession`).

use crate::agent::{Agent, Session};
use crate::engine::{Out, Sink, terminate};
use crate::gate::Ask;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Pending = Arc<Mutex<HashMap<i64, Sender<Value>>>>;

#[derive(Clone)]
struct Wire {
    out: Arc<Mutex<std::io::Stdout>>,
    pending: Pending,
    next_id: Arc<AtomicI64>,
}

impl Wire {
    fn send(&self, v: Value) {
        let mut out = self.out.lock().unwrap();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"result":result}));
    }

    fn fail(&self, id: &Value, code: i64, message: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}));
    }

    /// Una petición al cliente; espera su respuesta como mucho `timeout`.
    fn request(&self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let r = rx.recv_timeout(timeout).ok();
        self.pending.lock().unwrap().remove(&id);
        r
    }
}

struct Live {
    session: Mutex<Session>,
    pid: AtomicI32,
    cancelled: AtomicBool,
    busy: AtomicBool,
}

struct AcpSink {
    wire: Wire,
    session_id: String,
    confirm: Duration,
    first: AtomicBool,
}

static TOOL_N: AtomicU64 = AtomicU64::new(0);

fn tool_kind(name: &str) -> &'static str {
    match name {
        "Bash" => "execute",
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "write" | "edit" => "edit",
        "Read" | "read" => "read",
        "Grep" | "Glob" | "LS" | "WebSearch" => "search",
        "WebFetch" => "fetch",
        _ => "other",
    }
}

impl AcpSink {
    fn update(&self, update: Value) {
        self.wire.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.session_id,"update":update}}));
    }

    fn chunk(&self, text: &str, meta: Value) {
        // Entre mensajes, una línea en blanco para los clientes que solo concatenan.
        let sep = if self.first.swap(false, Ordering::SeqCst) {
            ""
        } else {
            "\n\n"
        };
        self.update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("{sep}{text}")},"_meta":{"jarvisZero":meta}}));
    }
}

impl Sink for AcpSink {
    /// Extensión de ACP (los métodos con «_» se pueden ignorar): lo que ha devuelto un conector.
    fn connector_result(&self, result: &Value) {
        self.wire.send(json!({"jsonrpc":"2.0","method":"_jarvis_zero/connector_result",
            "params":{"sessionId":self.session_id,"result":result}}));
    }

    /// Extensión de ACP: la sesión de un programa ha caducado o falta (para poder repararla).
    fn auth_required(&self, engine: &str, name: &str, message: &str) {
        self.wire.send(json!({"jsonrpc":"2.0","method":"_jarvis_zero/auth_required",
            "params":{"sessionId":self.session_id,"provider":engine,"name":name,"message":message}}));
    }

    fn emit(&self, out: Out) {
        match out {
            Out::Text(t) => self.chunk(&t, json!({"message":true})),
            Out::Notice(t) => self.chunk(&t, json!({"notice":true})),
            Out::Error(e) => self.chunk(&format!("Error: {e}"), json!({"error":true})),
            Out::Tool { name, input } => {
                let title = input["command"]
                    .as_str()
                    .or(input["file_path"].as_str())
                    .map(|d| format!("{name}: {d}"))
                    .unwrap_or(name.clone());
                self.update(json!({"sessionUpdate":"tool_call","toolCallId":format!("jz-{}", TOOL_N.fetch_add(1, Ordering::SeqCst)),
                    "title":title,"kind":tool_kind(&name),"status":"in_progress","rawInput":input,"_meta":{"jarvisZero":{"tool":name}}}));
            }
            Out::Session(_) => {}
        }
    }

    fn ask(&self, ask: &Ask) -> bool {
        let params = json!({"sessionId":self.session_id,
            "toolCall":{"toolCallId":format!("jz-{}", TOOL_N.fetch_add(1, Ordering::SeqCst)),"title":ask.question,
                "kind":tool_kind(&ask.call.tool),"status":"pending","rawInput":ask.call.input,
                "content":[{"type":"content","content":{"type":"text","text":ask.detail}}]},
            "options":[{"optionId":"allow","kind":"allow_once","name":"Permitir"},{"optionId":"reject","kind":"reject_once","name":"Rechazar"}],
            "_meta":{"jarvisZero":{"question":ask.question,"detail":ask.detail,"timeoutSeconds":self.confirm.as_secs()}}});
        let mut params = params;
        // Si es de un conector, también sus datos sueltos para enseñarlos legibles.
        if ask.call.tool == crate::policy::CONNECTOR_TOOL {
            let i = &ask.call.input;
            params["_meta"]["jarvisZero"]["connector"] = json!({"name": i["connector"], "title": i["title"], "tool": i["tool"],
                "toolTitle": i["toolTitle"], "arguments": i["arguments"], "destructive": i["destructive"]});
        }
        match self
            .wire
            .request("session/request_permission", params, self.confirm)
        {
            Some(r) => {
                r["result"]["outcome"]["outcome"] == "selected"
                    && r["result"]["outcome"]["optionId"] == "allow"
            }
            None => false,
        }
    }
}

fn meta<'a>(params: &'a Value, key: &str) -> &'a Value {
    let m = &params["_meta"]["jarvisZero"][key];
    if m.is_null() {
        &params["_meta"][key]
    } else {
        m
    }
}

fn apply_meta(session: &mut Session, params: &Value) {
    if let Some(models) = meta(params, "models").as_array() {
        session.models = models
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
    }
    if let Some(system) = meta(params, "systemPrompt").as_str() {
        session.system = system.into();
    }
}

/// El texto de una orden ACP (bloques de texto y recursos incrustados).
fn prompt_text(params: &Value) -> String {
    params["prompt"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().map(String::from),
            Some("resource") => b["resource"]["text"].as_str().map(|t| {
                format!(
                    "<archivo ruta=\"{}\">\n{t}\n</archivo>",
                    b["resource"]["uri"].as_str().unwrap_or("")
                )
            }),
            Some("resource_link") => b["uri"].as_str().map(|u| format!("(archivo: {u})")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn serve() -> i32 {
    let agent = Arc::new(Agent {
        cfg: crate::config::load(),
    });
    let wire = Wire {
        out: Arc::new(Mutex::new(std::io::stdout())),
        pending: Pending::default(),
        next_id: Arc::new(AtomicI64::new(1000)),
    };
    let mut live: HashMap<String, Arc<Live>> = HashMap::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = msg["id"].clone();
        let params = &msg["params"];
        let Some(method) = msg["method"].as_str() else {
            // Respuesta del cliente a una petición nuestra.
            if let Some(tx) = id
                .as_i64()
                .and_then(|i| wire.pending.lock().unwrap().remove(&i))
            {
                let _ = tx.send(msg.clone());
            }
            continue;
        };
        match method {
            "initialize" => wire.reply(&id, json!({"protocolVersion":1,
                "agentCapabilities":{"loadSession":true,"promptCapabilities":{"embeddedContext":true,"image":false,"audio":false}},
                "agentInfo":{"name":"jarvis-zero","title":"JarvisZero","version":env!("CARGO_PKG_VERSION")},"authMethods":[]})),
            "session/new" => {
                let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or(""));
                if !cwd.is_absolute() || !cwd.is_dir() {
                    wire.fail(&id, -32602, "cwd debe ser una carpeta absoluta que exista");
                    continue;
                }
                let mut session = Session::new(cwd);
                apply_meta(&mut session, params);
                session.save();
                let sid = session.id.clone();
                live.insert(sid.clone(), Arc::new(Live { session: Mutex::new(session), pid: AtomicI32::new(0), cancelled: AtomicBool::new(false), busy: AtomicBool::new(false) }));
                wire.reply(&id, json!({"sessionId":sid}));
            }
            "session/load" => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                let Some(mut session) = Session::load(sid) else {
                    wire.fail(&id, -32002, "no existe esa sesión");
                    continue;
                };
                if let Some(cwd) = params["cwd"].as_str().map(PathBuf::from).filter(|c| c.is_absolute() && c.is_dir()) {
                    session.cwd = cwd;
                }
                apply_meta(&mut session, params);
                let sink = AcpSink { wire: wire.clone(), session_id: sid.into(), confirm: Duration::from_secs(0), first: AtomicBool::new(true) };
                for (who, text) in &session.transcript {
                    let kind = if who == "usuario" { "user_message_chunk" } else { "agent_message_chunk" };
                    sink.update(json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}));
                }
                session.save();
                live.insert(sid.into(), Arc::new(Live { session: Mutex::new(session), pid: AtomicI32::new(0), cancelled: AtomicBool::new(false), busy: AtomicBool::new(false) }));
                wire.reply(&id, Value::Null);
            }
            "session/prompt" => {
                let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                let Some(state) = live.get(&sid).cloned() else {
                    wire.fail(&id, -32002, "no existe esa sesión");
                    continue;
                };
                if state.busy.swap(true, Ordering::SeqCst) {
                    wire.fail(&id, -32000, "la sesión ya está respondiendo a otra orden");
                    continue;
                }
                state.cancelled.store(false, Ordering::SeqCst);
                let text = prompt_text(params);
                let (wire, agent) = (wire.clone(), agent.clone());
                std::thread::spawn(move || {
                    let sink: Arc<dyn Sink> = Arc::new(AcpSink { wire: wire.clone(), session_id: sid, confirm: Duration::from_secs(agent.cfg.confirm_seconds), first: AtomicBool::new(true) });
                    let (result, meta) = {
                        let mut session = state.session.lock().unwrap();
                        let r = agent.prompt(&mut session, &text, sink, &state.pid, &state.cancelled);
                        // Qué programa lleva ahora la conversación y su identificador en él.
                        (r, json!({"jarvisZero":{"current":session.current,"backendSession":session.backend_session}}))
                    };
                    let cancelled = state.cancelled.load(Ordering::SeqCst);
                    state.busy.store(false, Ordering::SeqCst);
                    match result {
                        _ if cancelled => wire.reply(&id, json!({"stopReason":"cancelled","_meta":meta})),
                        Ok(()) => wire.reply(&id, json!({"stopReason":"end_turn","_meta":meta})),
                        Err(e) => {
                            let limit = crate::fallback::is_limit(&e);
                            wire.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":e,"data":{"limit":limit}}}));
                        }
                    }
                });
            }
            "session/cancel" => {
                if let Some(state) = params["sessionId"].as_str().and_then(|s| live.get(s)) {
                    state.cancelled.store(true, Ordering::SeqCst);
                    terminate(state.pid.load(Ordering::SeqCst));
                }
            }
            _ if !id.is_null() => wire.fail(&id, -32601, &format!("método no disponible: {method}")),
            _ => {}
        }
    }
    // El cliente se ha ido: que no queden programas colgando.
    for state in live.values() {
        state.cancelled.store(true, Ordering::SeqCst);
        terminate(state.pid.load(Ordering::SeqCst));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junta_el_texto_de_la_orden() {
        let p = json!({"prompt":[{"type":"text","text":"Mira esto"},{"type":"resource","resource":{"uri":"file:///a.txt","text":"hola"}},{"type":"image","data":"x"}]});
        assert_eq!(
            prompt_text(&p),
            "Mira esto\n<archivo ruta=\"file:///a.txt\">\nhola\n</archivo>"
        );
    }

    #[test]
    fn lee_las_extensiones() {
        let mut s = Session::default();
        apply_meta(
            &mut s,
            &json!({"_meta":{"jarvisZero":{"models":["codex","claude:haiku"],"systemPrompt":"Eres Jarvis"}}}),
        );
        assert_eq!(s.models, ["codex", "claude:haiku"]);
        assert_eq!(s.system, "Eres Jarvis");
    }
}
