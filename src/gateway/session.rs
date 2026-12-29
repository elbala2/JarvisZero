//! El protocolo del gateway por WebSocket (CONTRACT.md de JarvisMobile, §6, y extensiones del README).
//! Una conexión de cliente es una sesión de JarvisZero; los turnos van de uno en uno. Con `protocol: 2`
//! hay además nodos (`role: "node"`, [`super::nodes`]) y el respaldo con el modelo local del dispositivo
//! (`local_model` en `hello`, `generate_request`/`generate_result`). La 1 sigue valiendo tal cual.

use super::{Server, ws};
use crate::agent::Session;
use crate::engine::{Out, Sink, terminate};
use crate::gate::Ask;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Plazo para el primer mensaje (`hello`).
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Código de cierre si el token no vale (el contrato).
pub const CLOSE_UNAUTHORIZED: u16 = 4401;

/// Lo compartido entre el hilo que lee y el turno en marcha.
pub struct Conn {
    out: Mutex<TcpStream>,
    closed: AtomicBool,
    next: AtomicU64,
    tools: Mutex<HashMap<String, Sender<Value>>>,
    permissions: Mutex<HashMap<String, Sender<bool>>>,
    device_tools: Vec<Value>,
    confirm: Duration,
    /// El dispositivo que hay al otro lado (clase y nombre).
    pub(super) device: String,
    /// El cliente enseña preguntas de permiso aunque no tenga un turno en marcha
    /// (`hello.background_permissions`).
    background: bool,
    clients: Arc<super::clients::Clients>,
    /// Cuántas veces se ha cancelado (para notar una cancelación mientras se espera).
    cancels: AtomicU64,
    pid: AtomicI32,
    cancelled: AtomicBool,
    busy: AtomicBool,
    /// Los nodos del usuario (sus herramientas se ofrecen junto a las del móvil).
    nodes: Arc<super::nodes::Nodes>,
    /// v2: el modelo local que ofrece este cliente para el respaldo.
    local_model: Option<String>,
    /// Origen autenticado de la sesión: las acciones implícitas van a este equipo.
    desktop: bool,
    /// Habla el navegador FlameBird: sus herramientas son `navegador__…` y pasan por su arnés.
    browser: bool,
    gens: Mutex<HashMap<String, Sender<Result<String, String>>>>,
}

impl Conn {
    pub fn send(&self, v: Value) {
        let mut out = self.out.lock().unwrap();
        if ws::write_text(&mut *out, &v.to_string()).is_err() {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn id(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    /// Suelta todo lo que esté esperando al móvil (cancelación o desconexión).
    fn release_waits(&self) {
        self.tools.lock().unwrap().clear();
        self.permissions.lock().unwrap().clear();
        self.gens.lock().unwrap().clear();
    }

    fn stopped(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.cancelled.load(Ordering::SeqCst)
    }

    /// v2: pide al cliente una respuesta con su modelo local.
    fn generate(&self, prompt: &str, messages: &[Value]) -> Result<String, String> {
        let gid = self.id("g");
        let (tx, rx) = channel();
        self.gens.lock().unwrap().insert(gid.clone(), tx);
        self.send(
            json!({"type": "generate_request", "id": gid, "prompt": prompt, "messages": messages,
            "timeout": super::nodes::GENERATE_TIMEOUT.as_secs()}),
        );
        let result = super::nodes::wait(&rx, super::nodes::GENERATE_TIMEOUT, &|| self.stopped());
        self.gens.lock().unwrap().remove(&gid);
        result.map_err(|why| format!("el dispositivo no ha generado la respuesta: {why}"))?
    }

    /// ¿Puede enseñar ahora una pregunta de permiso?
    pub(super) fn can_ask(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && (self.background || self.busy.load(Ordering::SeqCst))
    }

    fn cancel(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
        terminate(self.pid.load(Ordering::SeqCst));
        self.release_waits();
    }
}

/// Lo que sale de un turno, hacia el móvil.
pub struct WsSink {
    conn: Arc<Conn>,
    prompt: String,
    first: AtomicBool,
    /// Proveedores sin sesión con los que se ha topado este turno (van también en el `error` final).
    auth: Mutex<Vec<Value>>,
    /// Recibe las preguntas de una tarea encargada a un nodo, que sigue aunque el turno acabe o la
    /// conexión se corte.
    task: bool,
}

/// Una línea para `info` cuando el modelo usa una herramienta del PC.
pub fn tool_info(name: &str, input: &Value) -> String {
    let short = name.strip_prefix("mcp__conectores__").unwrap_or(name);
    if let Some(t) = short.strip_prefix("movil__") {
        return format!("Usando el móvil: {t}");
    }
    let detail = [
        "description",
        "command",
        "file_path",
        "path",
        "url",
        "query",
    ]
    .iter()
    .find_map(|k| input[*k].as_str())
    .unwrap_or("");
    let detail: String = detail.chars().take(120).collect();
    if detail.is_empty() {
        format!("Usando {short}")
    } else {
        format!("Usando {short}: {detail}")
    }
}

/// Cada cuánto se mira, mientras se espera una confirmación, si hay que dejar de esperarla.
const ASK_POLL: Duration = Duration::from_millis(200);

impl WsSink {
    /// Pregunta a un cliente. `None`: se ha ido (o ya no puede enseñarla) sin contestar; hay que buscar otro.
    fn ask_on(
        &self,
        target: &Arc<Conn>,
        ask: &Ask,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Option<bool> {
        let qid = target.id("q");
        let (tx, rx) = channel();
        target.permissions.lock().unwrap().insert(qid.clone(), tx);
        let left = || deadline.saturating_duration_since(Instant::now());
        let mut request = json!({"type": "permission_request", "id": qid, "question": ask.question,
            "detail": ask.detail, "tool": ask.call.tool, "timeout": left().as_secs_f64().ceil() as u64});
        // El turno solo le dice algo a quien lo pidió.
        if Arc::ptr_eq(target, &self.conn) {
            request["prompt"] = self.prompt.clone().into();
        }
        // Si es de un conector, también los datos sueltos: el móvil lo enseña como tarjeta
        // («Enviar correo · Para · Asunto…») en vez del JSON recortado.
        if ask.call.tool == crate::policy::CONNECTOR_TOOL {
            let i = &ask.call.input;
            request["connector"] = json!({"name": i["connector"], "title": i["title"], "tool": i["tool"],
                "toolTitle": i["toolTitle"], "arguments": i["arguments"], "destructive": i["destructive"]});
        }
        // Del navegador, también los argumentos: FlameBird pregunta con lo que hay en la página.
        if ask.call.tool.starts_with(&format!("{}__", super::browser::NS)) {
            request["arguments"] = ask.call.input.clone();
        }
        target.send(request);
        let outcome = loop {
            match rx.recv_timeout(ASK_POLL.min(left())) {
                Ok(allow) => return Some(allow),
                // Soltada: el cliente se ha ido o el usuario ha cancelado en él.
                Err(RecvTimeoutError::Disconnected) => {
                    break (!target.closed.load(Ordering::SeqCst)).then_some(false);
                }
                Err(RecvTimeoutError::Timeout) if stop() || left().is_zero() => break Some(false),
                Err(RecvTimeoutError::Timeout) if !target.can_ask() => break None,
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        target.permissions.lock().unwrap().remove(&qid);
        // Puede haber contestado justo ahora.
        if let Ok(allow) = rx.try_recv() {
            return Some(allow);
        }
        // Ya no se espera su respuesta: que quite la pregunta.
        target.send(json!({"type": "permission_expired", "id": qid}));
        outcome
    }
}

impl Sink for WsSink {
    fn emit(&self, out: Out) {
        let id = &self.prompt;
        match out {
            Out::Text(t) => {
                // Cada mensaje completo del modelo es un `delta`; entre mensajes, una línea en blanco.
                let sep = if self.first.swap(false, Ordering::SeqCst) {
                    ""
                } else {
                    "\n\n"
                };
                self.conn
                    .send(json!({"type": "delta", "id": id, "text": format!("{sep}{t}")}));
            }
            Out::Notice(t) => self.conn.send(json!({"type": "info", "id": id, "text": t})),
            Out::Tool { name, input } => self.conn.send(
                json!({"type": "info", "id": id, "text": tool_info(&name, &input), "tool": name}),
            ),
            Out::Error(e) => self.conn.send(
                json!({"type": "info", "id": id, "text": format!("Error: {e}"), "error": true}),
            ),
            Out::Session(_) => {}
        }
    }

    fn ask(&self, ask: &Ask) -> bool {
        let origin = &self.conn;
        let cancels = origin.cancels.load(Ordering::SeqCst);
        let closed = || origin.closed.load(Ordering::SeqCst);
        // Cancelar es «no». Si quien pidió se va, su turno se para, pero una tarea del PC sigue.
        let stop = || {
            if self.task {
                !closed() && origin.cancels.load(Ordering::SeqCst) != cancels
            } else {
                origin.stopped()
            }
        };
        if self.task && !closed() && origin.busy.load(Ordering::SeqCst) && origin.stopped() {
            return false;
        }
        let deadline = Instant::now() + origin.confirm;
        while !stop() && Instant::now() < deadline {
            // Donde esté hablando el usuario; si nadie puede enseñarla, se espera a que alguien vuelva.
            match origin.clients.target(origin) {
                Some(target) => {
                    if let Some(allow) = self.ask_on(&target, ask, deadline, &stop) {
                        return allow;
                    }
                }
                None => std::thread::sleep(ASK_POLL),
            }
        }
        false
    }

    fn auth_required(&self, engine: &str, name: &str, message: &str) {
        let v = json!({"provider": engine, "name": name, "message": message});
        self.auth.lock().unwrap().push(v.clone());
        let mut note = v;
        note["type"] = "auth_required".into();
        note["id"] = self.prompt.clone().into();
        self.conn.send(note);
    }

    fn connector_result(&self, result: &Value) {
        let mut v = result.clone();
        v["type"] = "connector_result".into();
        v["id"] = self.prompt.clone().into();
        self.conn.send(v);
    }

    fn device_tools(&self) -> Vec<Value> {
        if self.conn.desktop {
            let mut tools = self.conn.nodes.tools();
            tools.extend(self.conn.device_tools.clone());
            tools
        } else {
            let mut tools = self.conn.device_tools.clone();
            // Un nodo solo es destino explícito (p. ej. `pc__ask`); nunca es fallback.
            tools.extend(self.conn.nodes.tools());
            tools
        }
    }

    fn device_call(&self, name: &str, arguments: &Value) -> Value {
        if let Some(tool) = name.strip_prefix(super::browser::NS).and_then(|t| t.strip_prefix("__")) {
            return self.browser_call(tool, arguments);
        }
        // El escritorio ofrece sus herramientas por esta misma conexión, como el móvil.
        if self.conn.desktop
            && let Some(tool) = name.strip_prefix(super::DESKTOP_NS).and_then(|t| t.strip_prefix("__"))
            && self.conn.device_tools.iter().any(|t| t["name"] == tool)
        {
            return self.desktop_call(tool, arguments);
        }
        // `<nodo>__<herramienta>`: destino explícito, solo por el flujo de nodos existente.
        if let Some((ns, tool)) = name.split_once("__") {
            let conn = self.conn.clone();
            // Cancelar el turno cancela también lo encargado; si quien pide se va, la tarea sigue.
            let cancel = || conn.cancelled.load(Ordering::SeqCst) && !conn.closed.load(Ordering::SeqCst);
            let gone = || conn.closed.load(Ordering::SeqCst);
            let task = arguments["tarea"]
                .as_str()
                .or(arguments["task"].as_str())
                .filter(|t| !t.trim().is_empty());
            let result = match (tool, task) {
                // Recoger una tarea: no hace falta que el nodo esté conectado ni se vuelve a ejecutar.
                ("status", _) => {
                    let wait = wait_seconds(arguments, Duration::ZERO);
                    self.conn.nodes.task(ns, task.unwrap_or(""), wait, &|| cancel() || gone())
                }
                ("ask", Some(task)) => {
                    let wait = wait_seconds(arguments, super::nodes::ASK_WAIT);
                    self.conn.nodes.task(ns, task, wait, &|| cancel() || gone())
                }
                _ => match self.conn.nodes.get(ns) {
                    None => json!({"error": "sin_conexion", "estado": "sin_conexion", "destino": ns,
                        "detail": format!("{} no está conectado ahora; no se ha encargado nada", super::nodes::destination(ns))}),
                    Some(node) => {
                        let asker: Arc<dyn Sink> = Arc::new(WsSink {
                            conn: self.conn.clone(),
                            prompt: self.prompt.clone(),
                            first: AtomicBool::new(false),
                            auth: Mutex::default(),
                            task: tool == "ask",
                        });
                        if tool == "ask" {
                            let wait = wait_seconds(arguments, super::nodes::ASK_WAIT);
                            node.start_task(arguments, asker, wait, &cancel, &gone)
                        } else {
                            node.call(tool, arguments, asker, &|| cancel() || gone())
                        }
                    }
                },
            };
            let reason = result["estado"]
                .as_str()
                .or(result["error"].as_str())
                .unwrap_or("ok");
            eprintln!(
                "jarvis-zero gateway: destino={ns} herramienta={tool} petición={} resultado={reason}",
                prompt_id(&self.prompt)
            );
            // El cliente sigue la tarea por su id: con «en_curso» o «sin_conexion» puede recogerla luego
            // (`task_status`); con «terminada» o «fallida» sabe que el modelo ya tiene el resultado.
            if result["tarea"].is_string() && result["estado"].is_string() {
                let mut note = result.clone();
                note["type"] = "task".into();
                note["id"] = self.prompt.clone().into();
                note["entregada"] = true.into();
                if let Some(o) = note.as_object_mut() {
                    o.remove("resultado");
                }
                self.conn.send(note);
            }
            return result;
        }
        if self.conn.closed.load(Ordering::SeqCst) {
            return json!({"error": "sin_conexion", "estado": "sin_conexion", "destino": "movil",
                "detail": "el móvil se ha desconectado; no se ha hecho nada"});
        }
        if self.conn.cancelled.load(Ordering::SeqCst) {
            return json!({"error": "cancelado", "destino": "movil", "detail": "el usuario ha cancelado la orden en el móvil"});
        }
        if self.conn.desktop {
            return json!({"error": "capacidad_no_disponible", "detail": "el PC de origen no tiene esa herramienta disponible"});
        }
        let cid = self.conn.id("c");
        let (tx, rx) = channel();
        self.conn.tools.lock().unwrap().insert(cid.clone(), tx);
        self.conn.send(json!({"type": "tool_call", "id": cid, "prompt": self.prompt, "name": name, "args": arguments}));
        let result = super::nodes::wait(
            &rx,
            Duration::from_secs(super::DEVICE_TIMEOUT_SECONDS),
            &|| self.conn.stopped(),
        );
        self.conn.tools.lock().unwrap().remove(&cid);
        result.unwrap_or_else(|why| {
            let reason = match why {
                _ if self.conn.closed.load(Ordering::SeqCst) => "sin_conexion",
                "cancelado" | "desconectado" => "cancelado",
                _ => "sin_respuesta",
            };
            eprintln!(
                "jarvis-zero gateway: destino=movil herramienta={name} petición={} resultado={reason}",
                prompt_id(&self.prompt)
            );
            device_failure(reason)
        })
    }

    fn stage(&self, task: &str, stage: &str) {
        if self.conn.closed.load(Ordering::SeqCst) {
            return;
        }
        // La misma señal de actividad del turno, con la etapa real de la tarea del PC.
        self.conn.send(
            json!({"type": "heartbeat", "id": self.prompt, "stage": stage, "tarea": task}),
        );
    }

    fn task_done(&self, task: &str, status: &Value) -> bool {
        if self.conn.closed.load(Ordering::SeqCst) {
            return false;
        }
        let mut note = status.clone();
        note["type"] = "task_done".into();
        note["id"] = self.prompt.clone().into();
        note["tarea"] = task.into();
        self.conn.send(note);
        !self.conn.closed.load(Ordering::SeqCst)
    }
}

impl WsSink {
    /// Una herramienta del propio Jarvis de escritorio que pide (hace la tarea con su JarvisZero local,
    /// sus permisos y su pantalla). Una tarea larga la devuelve él como «en_curso» con su id.
    fn desktop_call(&self, tool: &str, arguments: &Value) -> Value {
        let gone = || json!({"error": "sin_conexion", "estado": "sin_conexion", "destino": super::DESKTOP_NS,
            "detail": "el ordenador se ha desconectado; no se sabe si lo ha hecho"});
        if self.conn.closed.load(Ordering::SeqCst) {
            return gone();
        }
        if self.conn.cancelled.load(Ordering::SeqCst) {
            return json!({"error": "cancelado", "destino": super::DESKTOP_NS, "detail": "el usuario ha cancelado la orden"});
        }
        let cid = self.conn.id("c");
        let (tx, rx) = channel();
        self.conn.tools.lock().unwrap().insert(cid.clone(), tx);
        self.conn.send(json!({"type": "tool_call", "id": cid, "prompt": self.prompt, "name": tool, "args": arguments}));
        let result = super::nodes::wait(&rx, Duration::from_secs(super::DEVICE_TIMEOUT_SECONDS), &|| self.conn.stopped());
        self.conn.tools.lock().unwrap().remove(&cid);
        result.unwrap_or_else(|_| {
            if self.conn.closed.load(Ordering::SeqCst) {
                gone()
            } else {
                json!({"error": "sin_respuesta", "destino": super::DESKTOP_NS, "detail": "el ordenador no ha contestado a tiempo; no lo repitas sin preguntárselo al usuario"})
            }
        })
    }

    /// Una herramienta del navegador: el arnés del servidor decide, se pregunta al usuario si toca y
    /// solo entonces va al navegador, que vuelve a mirar la página antes de hacerlo.
    fn browser_call(&self, tool: &str, arguments: &Value) -> Value {
        use super::browser::{Verdict, audit, judge};
        let fail = |error: &str, detail: String| json!({"error": error, "destino": super::browser::NS, "detail": detail});
        if !self.conn.browser || !self.conn.device_tools.iter().any(|t| t["name"] == tool) {
            return fail("capacidad_no_disponible", "no hay un navegador FlameBird conectado con esa herramienta".into());
        }
        let verdict = judge(tool, arguments);
        let decision = match &verdict {
            Verdict::Allow => "permitida",
            Verdict::Ask { .. } => "preguntada",
            Verdict::Deny(_) => "denegada",
        };
        eprintln!(
            "jarvis-zero gateway: destino=navegador {} arnés={decision} petición={}",
            audit(tool, arguments),
            prompt_id(&self.prompt)
        );
        match verdict {
            Verdict::Deny(why) => {
                return fail("denegado", format!("No permitido por seguridad: {why}. No lo intentes de otra forma; explícaselo al usuario."));
            }
            Verdict::Ask { question, detail } => {
                let ask = crate::gate::Ask {
                    question,
                    detail,
                    call: crate::policy::Call {
                        tool: format!("{}__{tool}", super::browser::NS),
                        input: arguments.clone(),
                    },
                };
                if !self.ask(&ask) {
                    return fail("denegado", "El usuario NO lo ha permitido. No lo intentes de otra forma.".into());
                }
            }
            Verdict::Allow => {}
        }
        if self.conn.closed.load(Ordering::SeqCst) {
            return fail("sin_conexion", "el navegador se ha desconectado; no se ha hecho nada".into());
        }
        if self.conn.cancelled.load(Ordering::SeqCst) {
            return fail("cancelado", "el usuario ha cancelado la orden".into());
        }
        let cid = self.conn.id("c");
        let (tx, rx) = channel();
        self.conn.tools.lock().unwrap().insert(cid.clone(), tx);
        self.conn.send(json!({"type": "tool_call", "id": cid, "prompt": self.prompt, "name": tool, "args": arguments}));
        let result = super::nodes::wait(&rx, Duration::from_secs(super::DEVICE_TIMEOUT_SECONDS), &|| self.conn.stopped());
        self.conn.tools.lock().unwrap().remove(&cid);
        result.unwrap_or_else(|_| {
            if self.conn.closed.load(Ordering::SeqCst) {
                fail("sin_conexion", "el navegador se ha desconectado antes de contestar".into())
            } else {
                fail("sin_respuesta", format!("el navegador no ha contestado en {} s", super::DEVICE_TIMEOUT_SECONDS))
            }
        })
    }
}

/// `espera` (segundos) de la llamada, sin pasar de [`super::nodes::ASK_WAIT`].
fn wait_seconds(arguments: &Value, default: Duration) -> Duration {
    arguments["espera"]
        .as_f64()
        .or_else(|| arguments["espera"].as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or(default)
        .min(super::nodes::ASK_WAIT)
}

fn prompt_id(prompt: &str) -> &str {
    if prompt.is_empty() { "-" } else { prompt }
}

/// Por qué no ha llegado el resultado de una herramienta del móvil, con el destino real.
fn device_failure(reason: &str) -> Value {
    match reason {
        "sin_conexion" => json!({"error": "sin_conexion", "estado": "sin_conexion", "destino": "movil",
            "detail": "el móvil se ha desconectado antes de contestar; no se sabe si lo ha hecho"}),
        "cancelado" => json!({"error": "cancelado", "destino": "movil", "detail": "el usuario ha cancelado la orden en el móvil"}),
        _ => json!({"error": "sin_respuesta", "estado": "sin_respuesta", "destino": "movil",
            "detail": format!("el móvil no ha contestado en {} s (puede que siga esperando a que el usuario confirme en pantalla); no lo repitas sin preguntárselo", super::DEVICE_TIMEOUT_SECONDS)}),
    }
}

/// Entrega al turno la respuesta del móvil a una herramienta o a una pregunta de permiso.
fn deliver(conn: &Conn, msg: &Value) {
    let id = msg["id"].as_str().unwrap_or("");
    if msg["type"] == "tool_result" {
        match conn.tools.lock().unwrap().remove(id) {
            Some(tx) => {
                let _ = tx.send(msg.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            None => conn.send(json!({"type": "error", "id": id, "message": "no hay ninguna herramienta esperando ese resultado"})),
        }
    } else if msg["type"] == "generate_result" {
        if let Some(tx) = conn.gens.lock().unwrap().remove(id) {
            let _ = tx.send(super::nodes::generate_result(msg));
        }
    } else if let Some(tx) = conn.permissions.lock().unwrap().remove(id) {
        let _ = tx.send(msg["allow"] == true);
    }
}

/// La conversación para un modelo local (forma OpenAI): sistema y lo último de la transcripción, que
/// ya acaba en la orden actual.
pub fn fallback_messages(session: &Session) -> Vec<Value> {
    let system = [session.system.trim(), crate::engine::local::NOTE]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut messages = vec![json!({"role": "system", "content": system})];
    let talk: Vec<&(String, String)> = session
        .transcript
        .iter()
        .filter(|(who, _)| who == "usuario" || who == "asistente")
        .collect();
    for (who, text) in talk.iter().skip(talk.len().saturating_sub(30)) {
        messages.push(
            json!({"role": if who == "usuario" { "user" } else { "assistant" }, "content": text}),
        );
    }
    messages
}

/// Respaldo cuando ningún modelo del servidor ha podido: solo usa el modelo local del dispositivo
/// autenticado que pide. Nunca encadena un nodo como fallback implícito.
fn device_fallback(
    conn: &Arc<Conn>,
    session: &mut Session,
    prompt: &str,
    sink: &dyn Sink,
    error: &str,
) -> Option<String> {
    if conn.local_model.is_none() {
        return None;
    }
    let messages = fallback_messages(session);
    let short = crate::engine::tail(error, 160);
    let mut answer: Option<(String, String, String)> = None;
    if let Some(model) = &conn.local_model {
        sink.emit(Out::Notice(format!("Los modelos del servidor no han podido responder ({short}). Uso el modelo local de este dispositivo.")));
        match conn.generate(prompt, &messages) {
            Ok(text) => answer = Some((text, format!("dispositivo:{model}"), "dispositivo".into())),
            Err(e) => sink.emit(Out::Error(e)),
        }
    }
    let (text, brain, source) = answer?;
    sink.emit(Out::Text(text.clone()));
    session.note("asistente", &text);
    session.current = Some(brain);
    session.backend_session = None;
    session.save();
    Some(source)
}

/// Atiende la conexión ya aceptada (tras el 101). `reader` puede tener ya bytes leídos.
pub fn run<R: Read>(stream: TcpStream, reader: R, server: &Server) {
    let Ok(out) = stream.try_clone() else { return };
    let mut reader = ws::Reader::new(reader, true);
    let close = |code: u16, why: &str| {
        let mut s = &stream;
        let _ = ws::write_close(&mut s, code, why);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    };
    // 1. `hello` con el token.
    let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
    let hello: Value = loop {
        match reader.next() {
            Ok(ws::Message::Text(t)) => break serde_json::from_str(&t).unwrap_or_default(),
            Ok(ws::Message::Ping(p)) => {
                let mut s = &stream;
                let _ = ws::write_frame(&mut s, ws::PONG, &p, None);
            }
            Ok(ws::Message::Pong) => {}
            _ => return close(1002, "se esperaba hello"),
        }
    };
    if hello["type"] != "hello" || !server.authorized(hello["token"].as_str().unwrap_or("")) {
        return close(CLOSE_UNAUTHORIZED, "token no válido");
    }
    let protocol = hello["protocol"].as_u64().unwrap_or(1);
    if !(1..=super::PROTOCOL).contains(&protocol) {
        let mut s = &stream;
        let _ = ws::write_text(&mut s, &json!({"type": "error", "message": format!("protocolo no soportado (este gateway habla el {})", super::PROTOCOL)}).to_string());
        return close(4400, "protocolo");
    }
    let _ = stream.set_read_timeout(None);
    if hello["role"] == "node" {
        if protocol < 2 {
            let mut s = &stream;
            let _ = ws::write_text(
                &mut s,
                &json!({"type": "error", "message": "los nodos necesitan el protocolo 2"})
                    .to_string(),
            );
            return close(4400, "protocolo");
        }
        return super::nodes::serve(stream, reader, &server.nodes, &hello);
    }
    let desktop = hello["client"] == "desktop";
    let browser = hello["client"] == "browser";
    let device = hello["device"]
        .as_str()
        .unwrap_or("móvil")
        .chars()
        .take(60)
        .collect::<String>();

    // 2. La sesión: la que pida (si existe) o una nueva, con la lista de modelos del móvil.
    let mut session = hello["session"]
        .as_str()
        .and_then(Session::load)
        .filter(|s| s.cwd.is_dir())
        .unwrap_or_else(|| Session::new(server.workspace.clone()));
    // El origen es propio de la conexión autenticada: no se hereda de una sesión
    // anterior del otro dispositivo.
    session.system = server.system_prompt_for_client(
        &device,
        if browser { "browser" } else if desktop { "desktop" } else { "mobile" },
    );
    let asked: Vec<String> = hello["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    session.models = if !asked.is_empty() {
        asked
    } else if session.models.is_empty() {
        server.models()
    } else {
        session.models.clone()
    };
    // Una conexión sin hablar no deja nada en disco: la sesión se guarda con su primer mensaje.
    if !session.transcript.is_empty() {
        session.save();
    }
    let conn = Arc::new(Conn {
        out: Mutex::new(out),
        closed: AtomicBool::new(false),
        next: AtomicU64::new(1),
        tools: Mutex::default(),
        permissions: Mutex::default(),
        device_tools: if browser {
            if server.agent.cfg.gateway.browser_tools {
                super::browser::tools(&hello["tools"])
            } else {
                Vec::new()
            }
        } else if desktop {
            // Un escritorio que no declara herramientas (o el enlace de un orquestador) no ofrece ninguna.
            hello["tools"]
                .is_array()
                .then(|| super::device::from_hello(&hello["tools"]))
                .unwrap_or_default()
                .into_iter()
                .map(|mut t| {
                    t["_ns"] = super::DESKTOP_NS.into();
                    t
                })
                .collect()
        } else if !server.agent.cfg.gateway.device_tools {
            Vec::new()
        } else if hello.get("tools").is_some() {
            super::device::from_hello(&hello["tools"])
        } else {
            super::device::default_tools()
        },
        confirm: Duration::from_secs(server.agent.cfg.confirm_seconds),
        device: format!("{}:{device}", hello["client"].as_str().unwrap_or("mobile")),
        background: hello["background_permissions"] == true,
        clients: server.clients.clone(),
        cancels: AtomicU64::new(0),
        pid: AtomicI32::new(0),
        cancelled: AtomicBool::new(false),
        busy: AtomicBool::new(false),
        nodes: server.nodes.clone(),
        local_model: hello["local_model"]["name"]
            .as_str()
            .filter(|n| protocol >= 2 && !n.trim().is_empty())
            .map(String::from),
        desktop,
        browser,
        gens: Mutex::default(),
    });
    eprintln!("jarvis-zero gateway: conectado {device} ({})", session.id);
    let ready_tools = if desktop {
        let mut tools = conn.nodes.tools();
        tools.extend(conn.device_tools.clone());
        tools
    } else {
        conn.device_tools.clone()
    };
    let advertised_brain = server.brain(&session.models);
    let mut ready = json!({"type": "ready", "session": session.id, "brain": advertised_brain.clone(),
        "effective_model": advertised_brain, "requested_models": session.models, "protocol": protocol,
        "models": session.models, "tools": ready_tools.iter().filter_map(|t| t["name"].as_str()).collect::<Vec<_>>()});
    if protocol >= 2 {
        ready["nodes"] = json!(server.nodes.names());
        ready["features"] = json!(["nodes", "generate", "record", "auth"]);
    }
    conn.send(ready);
    server.clients.add(&conn);
    let session = Arc::new(Mutex::new(session));

    // 3. Mensajes.
    std::thread::scope(|scope| {
        loop {
            let msg = match reader.next() {
                Ok(ws::Message::Text(t)) => serde_json::from_str::<Value>(&t).unwrap_or_default(),
                Ok(ws::Message::Ping(p)) => {
                    let mut out = conn.out.lock().unwrap();
                    let _ = ws::write_frame(&mut *out, ws::PONG, &p, None);
                    continue;
                }
                Ok(ws::Message::Pong | ws::Message::Binary(_)) => continue,
                Ok(ws::Message::Close(_)) | Err(_) => break,
            };
            let id = msg["id"].clone();
            match msg["type"].as_str().unwrap_or("") {
                "ping" => conn.send(json!({"type": "pong"})),
                "prompt" => {
                    let text = msg["text"].as_str().unwrap_or("").trim().to_string();
                    // Las fotos se guardan en la carpeta de trabajo y el modelo las abre con Read.
                    let photos = save_photos(&session.lock().unwrap().cwd, &msg["images"]);
                    let agent_text = if photos.is_empty() { text.clone() } else {
                        format!("{text}\n\n[Fotos adjuntas por el usuario; ábrelas con la herramienta Read para verlas: {}]", photos.join(", "))
                    };
                    if text.is_empty() {
                        conn.send(json!({"type": "error", "id": id, "message": "la orden está vacía"}));
                        continue;
                    }
                    if conn.busy.swap(true, Ordering::SeqCst) {
                        conn.send(json!({"type": "error", "id": id, "message": "todavía estoy respondiendo a la orden anterior"}));
                        continue;
                    }
                    conn.cancelled.store(false, Ordering::SeqCst);
                    conn.clients.touch(&conn.device);
                    let (conn, session) = (conn.clone(), session.clone());
                    let prompt_id = id.as_str().map(String::from).unwrap_or_else(|| id.to_string());
                    // Acuse idempotente: el cliente puede reconciliar su burbuja
                    // local sin volver a pintarla.
                    conn.send(json!({"type":"accepted", "id":prompt_id, "text":text, "session":session.lock().unwrap().id}));
                    scope.spawn(move || {
                        let heartbeat_conn = conn.clone();
                        let heartbeat_id = prompt_id.clone();
                        let heartbeat_stop = Arc::new(AtomicBool::new(false));
                        let heartbeat_stop_thread = heartbeat_stop.clone();
                        let heartbeat = std::thread::spawn(move || {
                            // Se mira a menudo si hay que acabar: el «done» espera a este hilo.
                            let mut last = std::time::Instant::now();
                            while !heartbeat_stop_thread.load(Ordering::SeqCst) && !heartbeat_conn.stopped() {
                                std::thread::sleep(Duration::from_millis(50));
                                if last.elapsed() >= Duration::from_secs(5) {
                                    last = std::time::Instant::now();
                                    heartbeat_conn.send(json!({"type":"heartbeat", "id":heartbeat_id}));
                                }
                            }
                        });
                        let ws_sink = Arc::new(WsSink { conn: conn.clone(), prompt: prompt_id.clone(), first: AtomicBool::new(true), auth: Mutex::default(), task: false });
                        let sink: Arc<dyn Sink> = ws_sink.clone();
                        let mut session = session.lock().unwrap();
                        let result = server.agent.prompt(&mut session, &agent_text, sink.clone(), &conn.pid, &conn.cancelled);
                        // Si no ha podido ningún modelo del servidor: el modelo local del que pide o el de un nodo.
                        let fallback = match &result {
                            Err(e) if !conn.stopped() => device_fallback(&conn, &mut session, &prompt_id, sink.as_ref(), e),
                            _ => None,
                        };
                        heartbeat_stop.store(true, Ordering::SeqCst);
                        let _ = heartbeat.join();
                        conn.busy.store(false, Ordering::SeqCst);
                        match result {
                            _ if conn.cancelled.load(Ordering::SeqCst) => conn.send(json!({"type": "done", "id": prompt_id, "cancelled": true, "brain": session.current})),
                            Err(_) if fallback.is_some() => conn.send(json!({"type": "done", "id": prompt_id, "brain": session.current, "effective_model": session.current, "requested_models": session.models, "fallback": fallback})),
                            Ok(()) => conn.send(json!({"type": "done", "id": prompt_id, "brain": session.current, "effective_model": session.current, "requested_models": session.models})),
                            Err(e) => {
                                let mut v = json!({"type": "error", "id": prompt_id, "message": e, "limit": crate::fallback::is_limit(&e)});
                                let auth = std::mem::take(&mut *ws_sink.auth.lock().unwrap());
                                if !auth.is_empty() {
                                    v["auth"] = json!(auth);
                                }
                                conn.send(v)
                            }
                        }
                    });
                }
                "tool_result" | "permission_reply" | "generate_result" => deliver(&conn, &msg),
                // El cliente recoge una tarea encargada a un equipo (sin pasar por el modelo).
                "task_status" => {
                    let mut v = conn
                        .nodes
                        .task_for_client(msg["tarea"].as_str().unwrap_or(""));
                    v["type"] = "task".into();
                    v["id"] = id.clone();
                    conn.send(v);
                }
                // El cliente para una tarea encargada que seguía después de su turno.
                "task_cancel" => {
                    let mut v = conn.nodes.cancel_for_client(msg["tarea"].as_str().unwrap_or(""));
                    v["type"] = "task".into();
                    v["id"] = id.clone();
                    conn.send(v);
                }
                // Un turno que ha respondido el dispositivo solo: se apunta en la conversación sin
                // ejecutar nada. Espera su vez en otro hilo para no parar la lectura.
                "record" => {
                    let field = |k: &str| msg[k].as_str().unwrap_or("").trim().to_string();
                    let (user, assistant, model) = (field("user"), field("assistant"), field("model"));
                    let rid = msg["id"].as_str().unwrap_or("").to_string();
                    if rid.is_empty() || user.is_empty() || assistant.is_empty() {
                        conn.send(json!({"type": "error", "id": id, "message": "«record» necesita id, user y assistant"}));
                        continue;
                    }
                    let (conn, session) = (conn.clone(), session.clone());
                    scope.spawn(move || {
                        let mut session = session.lock().unwrap();
                        let model = if model.is_empty() { "local" } else { &model };
                        let new = session.record(&rid, &user, &assistant, model);
                        conn.send(json!({"type": "recorded", "id": rid, "session": session.id, "duplicate": !new}));
                    });
                }
                "cancel" => {
                    if conn.busy.load(Ordering::SeqCst) {
                        conn.cancel();
                    }
                }
                other => conn.send(json!({"type": "error", "id": id, "message": format!("mensaje desconocido: «{other}»")})),
            }
        }
        // El móvil se ha ido: no se deja nada trabajando ni esperando.
        conn.closed.store(true, Ordering::SeqCst);
        server.clients.remove(&conn);
        conn.cancel();
    });
    let _ = stream.shutdown(std::net::Shutdown::Both);
    eprintln!("jarvis-zero gateway: desconectado {device}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Gate;
    use crate::policy::Call;
    use std::net::TcpListener;
    use std::path::Path;

    /// Una conexión con el otro extremo del socket para leer lo que se le manda al móvil.
    fn pair(confirm: u64) -> (Arc<Conn>, ws::Reader<TcpStream>) {
        client(confirm, "mobile:Pixel", false, &Arc::default())
    }

    /// Como [`pair`], con su dispositivo y entre los clientes de `clients`.
    fn client(
        confirm: u64,
        device: &str,
        background: bool,
        clients: &Arc<super::super::clients::Clients>,
    ) -> (Arc<Conn>, ws::Reader<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        let conn = Arc::new(Conn {
            out: Mutex::new(server),
            closed: AtomicBool::new(false),
            next: AtomicU64::new(1),
            tools: Mutex::default(),
            permissions: Mutex::default(),
            device_tools: super::super::device::default_tools(),
            confirm: Duration::from_secs(confirm),
            device: device.into(),
            background,
            clients: clients.clone(),
            cancels: AtomicU64::new(0),
            pid: AtomicI32::new(0),
            cancelled: AtomicBool::new(false),
            busy: AtomicBool::new(true),
            nodes: Arc::default(),
            local_model: None,
            desktop: false,
            browser: false,
            gens: Mutex::default(),
        });
        (conn, ws::Reader::new(client, false))
    }

    fn next_json(r: &mut ws::Reader<TcpStream>) -> Value {
        match r.next().unwrap() {
            ws::Message::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lo_peligroso_se_pregunta_al_movil_por_la_misma_puerta() {
        let (conn, mut phone) = pair(30);
        let sink: Arc<dyn Sink> = Arc::new(WsSink {
            conn: conn.clone(),
            prompt: "p1".into(),
            first: AtomicBool::new(true),
            auth: Mutex::default(),
            task: false,
        });
        let gate = Arc::new(Gate::new(Path::new("/tmp"), sink, false));
        let call = Call {
            tool: "Bash".into(),
            input: json!({"command": "rm -rf ~/Documentos", "description": "borrar los documentos"}),
        };
        for answer in [false, true] {
            let g = gate.clone();
            let c = call.clone();
            let waiting = std::thread::spawn(move || g.decide(&c).0);
            let q = next_json(&mut phone);
            assert_eq!(q["type"], "permission_request");
            assert_eq!(q["prompt"], "p1");
            assert!(
                q["question"]
                    .as_str()
                    .unwrap()
                    .starts_with("Necesito permiso"),
                "{q}"
            );
            deliver(
                &conn,
                &json!({"type": "permission_reply", "id": q["id"], "allow": answer}),
            );
            assert_eq!(waiting.join().unwrap(), answer);
        }
        // Lo inofensivo no pregunta.
        assert!(
            gate.decide(&Call {
                tool: "Read".into(),
                input: json!({"file_path": "/tmp/x"})
            })
            .0
        );
    }

    #[test]
    fn sin_respuesta_es_no_y_se_avisa() {
        let (conn, mut phone) = pair(1);
        let sink = WsSink {
            conn: conn.clone(),
            prompt: "p1".into(),
            first: AtomicBool::new(true),
            auth: Mutex::default(),
            task: false,
        };
        let ask = Ask {
            question: "¿Borrar?".into(),
            detail: String::new(),
            call: Call {
                tool: "Bash".into(),
                input: json!({}),
            },
        };
        assert!(!sink.ask(&ask));
        assert_eq!(next_json(&mut phone)["type"], "permission_request");
        assert_eq!(next_json(&mut phone)["type"], "permission_expired");
        // Cancelado: ni se pregunta.
        conn.cancel();
        assert!(!sink.ask(&ask));
    }

    fn ask_in_thread(conn: &Arc<Conn>, task: bool) -> std::thread::JoinHandle<bool> {
        let sink = WsSink {
            conn: conn.clone(),
            prompt: "p1".into(),
            first: AtomicBool::new(false),
            auth: Mutex::default(),
            task,
        };
        let ask = Ask {
            question: "¿Borrar?".into(),
            detail: String::new(),
            call: Call {
                tool: "Bash".into(),
                input: json!({}),
            },
        };
        std::thread::spawn(move || sink.ask(&ask))
    }

    fn reply(conn: &Conn, q: &Value, allow: bool) {
        assert_eq!(q["type"], "permission_request", "{q}");
        deliver(
            conn,
            &json!({"type": "permission_reply", "id": q["id"], "allow": allow}),
        );
    }

    #[test]
    fn se_pregunta_en_el_dispositivo_desde_el_que_habla_el_usuario() {
        let clients = Arc::default();
        let (pc, mut pc_screen) = client(30, "desktop:Escritorio", false, &clients);
        let (phone, mut phone_screen) = client(30, "mobile:Pixel", true, &clients);
        clients.add(&pc);
        clients.add(&phone);
        phone.busy.store(false, Ordering::SeqCst);
        // Habla desde el PC: en el PC, aunque el móvil esté conectado.
        clients.touch(&pc.device);
        let waiting = ask_in_thread(&pc, false);
        let q = next_json(&mut pc_screen);
        assert_eq!(q["prompt"], "p1");
        reply(&pc, &q, true);
        assert!(waiting.join().unwrap());
        // Pasa a hablar desde el móvil: lo que encargó el PC se pregunta en el móvil.
        clients.touch(&phone.device);
        let waiting = ask_in_thread(&pc, true);
        let q = next_json(&mut phone_screen);
        assert!(q.get("prompt").is_none(), "{q}");
        assert_eq!(q["timeout"], 30);
        reply(&phone, &q, true);
        assert!(waiting.join().unwrap());
        // Sin turno en marcha, un cliente que no enseña preguntas sueltas no cuenta.
        clients.touch(&pc.device);
        pc.busy.store(false, Ordering::SeqCst);
        let waiting = ask_in_thread(&pc, true);
        let q = next_json(&mut phone_screen);
        reply(&phone, &q, false);
        assert!(!waiting.join().unwrap());
    }

    #[test]
    fn si_el_movil_se_desconecta_se_vuelve_a_preguntar_al_reconectar() {
        let clients = Arc::default();
        let (old, mut old_screen) = client(30, "mobile:Pixel", true, &clients);
        clients.add(&old);
        clients.touch(&old.device);
        let waiting = ask_in_thread(&old, true);
        assert_eq!(next_json(&mut old_screen)["type"], "permission_request");
        // Se corta con la pregunta en pantalla: no es un «no».
        old.closed.store(true, Ordering::SeqCst);
        clients.remove(&old);
        old.cancel();
        let (new, mut new_screen) = client(30, "mobile:Pixel", true, &clients);
        clients.add(&new);
        let q = next_json(&mut new_screen);
        reply(&new, &q, true);
        assert!(waiting.join().unwrap());
        // En cambio, lo que pide el propio turno se deniega si su cliente se ha ido.
        assert!(!ask_in_thread(&old, false).join().unwrap());
    }

    #[test]
    fn cancelar_mientras_se_pregunta_es_no_y_quita_la_pregunta() {
        for task in [false, true] {
            let (conn, mut phone) = pair(30);
            let waiting = ask_in_thread(&conn, task);
            assert_eq!(next_json(&mut phone)["type"], "permission_request");
            conn.cancel();
            assert!(!waiting.join().unwrap());
            assert_eq!(next_json(&mut phone)["type"], "permission_expired");
        }
    }

    #[test]
    fn las_herramientas_del_movil_van_y_vuelven() {
        let (conn, mut phone) = pair(30);
        let sink = Arc::new(WsSink {
            conn: conn.clone(),
            prompt: "p1".into(),
            first: AtomicBool::new(true),
            auth: Mutex::default(),
            task: false,
        });
        let s = sink.clone();
        let waiting = std::thread::spawn(move || {
            s.device_call(
                "reminder_create",
                &json!({"text": "taller", "at": "2026-12-13T09:00:00+01:00"}),
            )
        });
        let call = next_json(&mut phone);
        assert_eq!(
            (call["type"].as_str(), call["name"].as_str()),
            (Some("tool_call"), Some("reminder_create"))
        );
        assert_eq!(call["args"]["text"], "taller");
        deliver(
            &conn,
            &json!({"type": "tool_result", "id": call["id"], "result": {"id": "r1", "ok": true}}),
        );
        assert_eq!(waiting.join().unwrap(), json!({"id": "r1", "ok": true}));
        // Un resultado que nadie espera: error al móvil.
        deliver(
            &conn,
            &json!({"type": "tool_result", "id": "c99", "result": {}}),
        );
        assert_eq!(next_json(&mut phone)["type"], "error");
        sink.emit(Out::Text("Hecho.".into()));
        sink.emit(Out::Text("Y otra cosa.".into()));
        assert_eq!(next_json(&mut phone)["text"], "Hecho.");
        assert_eq!(next_json(&mut phone)["text"], "\n\nY otra cosa.");
    }

    #[test]
    fn describe_las_herramientas_del_pc() {
        assert_eq!(
            tool_info(
                "Bash",
                &json!({"command": "ls", "description": "listar archivos"})
            ),
            "Usando Bash: listar archivos"
        );
        assert_eq!(
            tool_info("mcp__conectores__movil__reminder_create", &json!({})),
            "Usando el móvil: reminder_create"
        );
        assert_eq!(
            tool_info("mcp__conectores__notion__search", &json!({"query": "x"})),
            "Usando notion__search: x"
        );
        assert_eq!(tool_info("Glob", &json!({})), "Usando Glob");
    }

    #[test]
    fn los_fallos_del_movil_nombran_el_destino_y_distinguen_el_motivo() {
        for (reason, error) in [("sin_conexion", "sin_conexion"), ("sin_respuesta", "sin_respuesta"), ("cancelado", "cancelado")] {
            let v = device_failure(reason);
            assert_eq!((v["error"].as_str(), v["destino"].as_str()), (Some(error), Some("movil")), "{v}");
            assert!(v["detail"].as_str().unwrap().contains("móvil"), "{v}");
        }
        assert!(!device_failure("sin_respuesta")["detail"].as_str().unwrap().contains("PC"));
    }

    #[test]
    fn la_espera_no_pasa_del_tope() {
        assert_eq!(wait_seconds(&json!({}), Duration::ZERO), Duration::ZERO);
        assert_eq!(wait_seconds(&json!({"espera": 2}), Duration::ZERO), Duration::from_secs(2));
        assert_eq!(wait_seconds(&json!({"espera": "3"}), Duration::ZERO), Duration::from_secs(3));
        assert_eq!(wait_seconds(&json!({"espera": 9999}), Duration::ZERO), super::super::nodes::ASK_WAIT);
        assert_eq!(wait_seconds(&json!({"espera": -1}), super::super::nodes::ASK_WAIT), super::super::nodes::ASK_WAIT);
    }
}

/// Guarda las fotos de un turno (`[{name, mime, data}]`, `data` en base64) en `<cwd>/.jarvis-fotos`
/// y devuelve sus rutas. Las de más de un día se borran al guardar otras.
fn save_photos(cwd: &std::path::Path, images: &Value) -> Vec<String> {
    use base64::Engine;
    let Some(list) = images.as_array().filter(|l| !l.is_empty()) else { return Vec::new() };
    let dir = cwd.join(".jarvis-fotos");
    if std::fs::create_dir_all(&dir).is_err() {
        return Vec::new();
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(24 * 3600));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut paths = Vec::new();
    for (i, img) in list.iter().take(8).enumerate() {
        let Some(bytes) = img["data"].as_str().and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok()) else { continue };
        let ext = match img["mime"].as_str().unwrap_or("") {
            "image/png" => "png",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "jpg",
        };
        let path = dir.join(format!("{stamp}-{i}.{ext}"));
        if std::fs::write(&path, bytes).is_ok() {
            paths.push(path.to_string_lossy().into_owned());
        }
    }
    paths
}
