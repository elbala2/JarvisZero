//! Nodos (protocolo v2): equipos del usuario (su PC) que se conectan SALIENTES al gateway con
//! `hello.role = "node"` y ofrecen sus herramientas y su modelo local. El modelo los ve como
//! `<nodo>__<herramienta>` dentro del puente de conectores (p. ej. `pc__ask`), solo mientras el nodo
//! está conectado. Lo que haga el nodo pasa por su propia política de permisos; si tiene que preguntar,
//! la pregunta llega por aquí y se reenvía al cliente que hizo la petición.
//!
//! `ask` es una tarea: se confirma al instante con un id (`tarea`), sigue en el PC aunque la llamada
//! MCP termine o el nodo se reconecte, y se recoge con `status` (o `ask` con `tarea`). Las tareas
//! viven en [`Tasks`], que es del gateway y no de la conexión del nodo.

use super::ws;
use crate::engine::{Out, Sink};
use crate::gate::Ask;
use crate::policy::Call;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Cuánto se espera a una herramienta corta de un nodo (`notify`…).
pub const NODE_TIMEOUT: Duration = Duration::from_secs(90);
/// Lo más que espera `ask` (o recoger una tarea) antes de contestar «en_curso». Por debajo del plazo
/// del puente MCP ([`super::DEVICE_TIMEOUT_SECONDS`]) para que nunca gane la carrera el puente.
pub const ASK_WAIT: Duration = Duration::from_secs(90);
/// Cuánto se guarda una tarea terminada para poder recogerla.
const TASK_RETENTION: Duration = Duration::from_secs(6 * 60 * 60);
/// Cuánto se espera a una generación con un modelo local (de un nodo o del cliente).
pub const GENERATE_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Node {
    /// Espacio de nombres de sus herramientas (`pc`, `portatil`…).
    pub name: String,
    pub device: String,
    pub tools: Vec<Value>,
    /// El modelo local que ofrece (si tiene).
    pub local_model: Option<String>,
    out: Mutex<TcpStream>,
    closed: AtomicBool,
    next: AtomicU64,
    /// Herramientas cortas en marcha: id → (resultado, quién la pidió, para reenviarle preguntas y avisos).
    calls: Mutex<HashMap<String, (Sender<Value>, Arc<dyn Sink>)>>,
    /// Las tareas (`ask`) del gateway: sobreviven a esta conexión.
    tasks: Arc<Tasks>,
    gens: Mutex<HashMap<String, Sender<Result<String, String>>>>,
}

/// Espera a un canal sin pasarse del plazo y dejando de esperar si `stop()` (cancelado o desconectado).
pub fn wait<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<T, &'static str> {
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(v) => return Ok(v),
            Err(RecvTimeoutError::Disconnected) => return Err("desconectado"),
            Err(RecvTimeoutError::Timeout) if stop() => return Err("cancelado"),
            Err(RecvTimeoutError::Timeout) if start.elapsed() >= timeout => {
                return Err("sin respuesta a tiempo");
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Cómo se nombra el destino en los mensajes: «el PC «pc»».
pub fn destination(node: &str) -> String {
    format!("el PC «{node}»")
}

// ─────────────────────────── Tareas ───────────────────────────

enum TaskState {
    Running,
    Done(Value),
    Failed(Value),
}

struct Task {
    node: String,
    state: TaskState,
    /// La última etapa que ha contado el nodo («Compilando…»).
    stage: Option<String>,
    started: Instant,
    finished: Option<Instant>,
    /// Quien la encargó: recibe las preguntas de permiso, los avisos y las etapas.
    asker: Option<Arc<dyn Sink>>,
    /// Llamadas del modelo esperando ahora mismo su resultado (`ask` o `status` con `espera`).
    waiters: usize,
    /// El resultado final ya lo tiene alguien (el modelo o el cliente, con `task_done`/`task_status`).
    delivered: bool,
}

/// Las tareas encargadas a los nodos de este gateway. No guarda la orden ni el resultado en disco.
#[derive(Default)]
pub struct Tasks {
    map: Mutex<HashMap<String, Task>>,
    changed: Condvar,
}

impl Tasks {
    /// Un id que no se repite aunque el nodo se reconecte (no es un contador por conexión).
    fn new_id() -> String {
        static N: AtomicU64 = AtomicU64::new(0);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        format!("t{ms:x}-{}", N.fetch_add(1, Ordering::SeqCst))
    }

    fn insert(&self, id: &str, node: &str, asker: Option<Arc<dyn Sink>>) {
        let mut map = self.map.lock().unwrap();
        map.retain(|_, t| t.finished.is_none_or(|f| f.elapsed() < TASK_RETENTION));
        map.insert(
            id.to_string(),
            Task {
                node: node.to_string(),
                state: TaskState::Running,
                stage: None,
                started: Instant::now(),
                finished: None,
                asker,
                waiters: 0,
                delivered: false,
            },
        );
    }

    /// El resultado de una tarea. Devuelve `false` si no es una tarea o ya estaba terminada (un
    /// reenvío tras reconectar no cambia nada).
    fn finish(&self, id: &str, result: Value) -> bool {
        let push = {
            let mut map = self.map.lock().unwrap();
            let Some(task) = map.get_mut(id) else {
                return false;
            };
            if !matches!(task.state, TaskState::Running) {
                return true;
            }
            task.state = if result.get("error").is_none() {
                TaskState::Done(result)
            } else {
                TaskState::Failed(result)
            };
            task.finished = Some(Instant::now());
            let asker = task.asker.take();
            self.changed.notify_all();
            // Si ninguna llamada del modelo lo está esperando, se avisa a quien lo encargó (su cliente),
            // salvo que la haya parado él.
            (task.waiters == 0 && !task.delivered).then_some(asker).flatten()
        };
        if let Some(asker) = push {
            let status = self.status(id, &|_| true);
            if asker.task_done(id, &status) {
                if let Some(t) = self.map.lock().unwrap().get_mut(id) {
                    t.delivered = true;
                }
            }
        }
        true
    }

    fn asker(&self, id: &str) -> Option<Arc<dyn Sink>> {
        self.map
            .lock()
            .unwrap()
            .get(id)
            .and_then(|t| t.asker.clone())
    }

    /// Una etapa nueva de una tarea en marcha: se guarda y se pasa a quien la encargó.
    fn progress(&self, id: &str, stage: &str) {
        let asker = {
            let mut map = self.map.lock().unwrap();
            let Some(task) = map.get_mut(id) else { return };
            if !matches!(task.state, TaskState::Running) {
                return;
            }
            let stage: String = stage.trim().chars().take(120).collect();
            if !stage.is_empty() {
                task.stage = Some(stage);
            }
            task.asker.clone().zip(task.stage.clone())
        };
        if let Some((asker, stage)) = asker {
            asker.stage(id, &stage);
        }
    }

    /// Espera a que termine (como mucho `timeout`, o hasta que `stop()`).
    fn wait(&self, id: &str, timeout: Duration, stop: &dyn Fn() -> bool) {
        let start = Instant::now();
        let mut map = self.map.lock().unwrap();
        if let Some(t) = map.get_mut(id) {
            t.waiters += 1;
        }
        while map
            .get(id)
            .is_some_and(|t| matches!(t.state, TaskState::Running))
            && start.elapsed() < timeout
            && !stop()
        {
            map = self
                .changed
                .wait_timeout(map, Duration::from_millis(300))
                .unwrap()
                .0;
        }
        if let Some(t) = map.get_mut(id) {
            t.waiters = t.waiters.saturating_sub(1);
        }
    }

    /// El estado, y si ya ha terminado, queda como entregado (a quien lo pide ahora). `entregada`: si
    /// ya lo tenía alguien antes.
    fn take(&self, id: &str, connected: &dyn Fn(&str) -> bool) -> Value {
        let mut v = self.status(id, connected);
        if matches!(v["estado"].as_str(), Some("terminada" | "fallida")) {
            if let Some(t) = self.map.lock().unwrap().get_mut(id) {
                v["entregada"] = t.delivered.into();
                t.delivered = true;
            }
        }
        v
    }

    /// El estado de una tarea, como lo ve el modelo. `connected`: ¿está conectado su nodo?
    fn status(&self, id: &str, connected: &dyn Fn(&str) -> bool) -> Value {
        let map = self.map.lock().unwrap();
        let Some(task) = map.get(id) else {
            return json!({"error": "tarea_desconocida", "tarea": id,
                "detail": format!("no hay ninguna tarea «{id}» (puede que el servidor se haya reiniciado o que haya caducado)")});
        };
        let dest = destination(&task.node);
        let ns = &task.node;
        match &task.state {
            TaskState::Running if !connected(&task.node) => json!({
                "estado": "sin_conexion", "tarea": id, "destino": task.node, "error": "sin_conexion",
                "detail": format!("{dest} no está conectado ahora. La tarea no se ha perdido: si sigue en marcha allí, su resultado llegará cuando vuelva a conectarse; consúltala luego con {ns}__status."),
            }),
            TaskState::Running => {
                let mut v = json!({
                    "estado": "en_curso", "tarea": id, "destino": task.node,
                    "segundos": task.started.elapsed().as_secs(),
                    "detail": format!("La tarea sigue en marcha en {dest}. NO la vuelvas a encargar: dile al usuario que sigue en curso y recoge el resultado más tarde con {ns}__status y este id."),
                });
                if let Some(stage) = &task.stage {
                    v["etapa"] = stage.clone().into();
                }
                v
            }
            TaskState::Done(result) => {
                json!({"estado": "terminada", "tarea": id, "destino": task.node, "resultado": result})
            }
            TaskState::Failed(result) => {
                let why = result["detail"]
                    .as_str()
                    .or(result["error"].as_str())
                    .unwrap_or("sin detalle");
                json!({"estado": "fallida", "tarea": id, "destino": task.node, "error": "tarea_fallida",
                    "detail": format!("la tarea ha fallado en {dest}: {why}"), "resultado": result})
            }
        }
    }
}

impl Node {
    pub fn send(&self, v: Value) {
        let mut out = self.out.lock().unwrap();
        if ws::write_text(&mut *out, &v.to_string()).is_err() {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn id(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Ejecuta una herramienta corta en el nodo. `asker` recibe las preguntas de permiso y los avisos.
    pub fn call(
        &self,
        tool: &str,
        arguments: &Value,
        asker: Arc<dyn Sink>,
        stop: &dyn Fn() -> bool,
    ) -> Value {
        if !self.tools.iter().any(|t| t["name"] == tool) {
            return json!({"error": "desconocida", "detail": format!("{} no tiene la herramienta «{tool}»", destination(&self.name))});
        }
        let cid = self.id("n");
        let (tx, rx) = channel();
        self.calls.lock().unwrap().insert(cid.clone(), (tx, asker));
        self.send(json!({"type": "tool_call", "id": cid, "name": tool, "args": arguments}));
        let result = wait(&rx, NODE_TIMEOUT, &|| stop() || self.closed());
        self.calls.lock().unwrap().remove(&cid);
        result.unwrap_or_else(|why| {
            let dest = destination(&self.name);
            match why {
                "cancelado" if self.closed() => json!({"error": "sin_conexion", "detail": format!("{dest} se ha desconectado")}),
                "desconectado" => json!({"error": "sin_conexion", "detail": format!("{dest} se ha desconectado")}),
                "cancelado" => {
                    self.send(json!({"type": "cancel", "id": cid}));
                    json!({"error": "cancelado", "detail": format!("se ha cancelado la petición a {dest}")})
                }
                _ => json!({"error": "sin_respuesta", "detail": format!("{dest} no ha contestado a tiempo")}),
            }
        })
    }

    /// Encarga una tarea (`ask`) al nodo: se confirma al instante con un id y sigue en el PC. Espera
    /// como mucho `wait_for` a que termine; si no, devuelve `{estado: "en_curso", tarea}`.
    /// `cancel()`: el usuario ha cancelado el turno (se cancela también la tarea); `gone()`: quien pide
    /// se ha ido (se deja de esperar, la tarea sigue).
    pub fn start_task(
        &self,
        arguments: &Value,
        asker: Arc<dyn Sink>,
        wait_for: Duration,
        cancel: &dyn Fn() -> bool,
        gone: &dyn Fn() -> bool,
    ) -> Value {
        let mut args = arguments.clone();
        if let Some(o) = args.as_object_mut() {
            for k in ["tarea", "task", "espera"] {
                o.remove(k);
            }
        }
        if args["prompt"].as_str().is_none_or(|p| p.trim().is_empty()) {
            return json!({"error": "falta_prompt", "detail": "hace falta «prompt» (o «tarea» para recoger una tarea anterior)"});
        }
        let id = Tasks::new_id();
        self.tasks.insert(&id, &self.name, Some(asker));
        self.send(json!({"type": "tool_call", "id": id, "name": "ask", "args": args}));
        eprintln!(
            "jarvis-zero gateway: tarea {id} encargada a {}",
            destination(&self.name)
        );
        self.tasks
            .wait(&id, wait_for, &|| cancel() || gone() || self.closed());
        if cancel() && !gone() && !self.closed() {
            self.send(json!({"type": "cancel", "id": id}));
        }
        let mut v = self.tasks.take(&id, &|_| !self.closed());
        if let Some(o) = v.as_object_mut() {
            o.remove("entregada");
        }
        v
    }

    /// Pide al nodo una respuesta con su modelo local (mensajes en forma OpenAI).
    pub fn generate(&self, messages: &[Value], stop: &dyn Fn() -> bool) -> Result<String, String> {
        let gid = self.id("g");
        let (tx, rx) = channel();
        self.gens.lock().unwrap().insert(gid.clone(), tx);
        self.send(json!({"type": "generate_request", "id": gid, "messages": messages, "timeout": GENERATE_TIMEOUT.as_secs()}));
        let result = wait(&rx, GENERATE_TIMEOUT, &|| stop() || self.closed());
        self.gens.lock().unwrap().remove(&gid);
        result.map_err(|why| {
            format!(
                "el equipo «{}» no ha generado la respuesta: {why}",
                self.name
            )
        })?
    }

    /// Un mensaje del nodo.
    fn handle(self: &Arc<Self>, msg: &Value) {
        let id = msg["id"].as_str().unwrap_or("").to_string();
        match msg["type"].as_str().unwrap_or("") {
            "ping" => self.send(json!({"type": "pong"})),
            "tool_result" => {
                let result = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                if let Some((tx, _)) = self.calls.lock().unwrap().remove(&id) {
                    let _ = tx.send(result);
                } else if self.tasks.finish(&id, result) {
                    eprintln!("jarvis-zero gateway: tarea {id} terminada en {}", destination(&self.name));
                }
            }
            "progress" => {
                if let Some(stage) = msg["stage"].as_str() {
                    self.tasks.progress(msg["call"].as_str().unwrap_or(""), stage);
                }
            }
            "generate_result" => {
                if let Some(tx) = self.gens.lock().unwrap().remove(&id) {
                    let _ = tx.send(generate_result(msg));
                }
            }
            "info" => {
                let asker = self.asker(msg["call"].as_str().unwrap_or(""));
                if let (Some(asker), Some(text)) = (asker, msg["text"].as_str()) {
                    asker.emit(Out::Notice(format!("{}: {text}", self.device)));
                }
            }
            "auth_required" => {
                if let Some(asker) = self.asker(msg["call"].as_str().unwrap_or("")) {
                    let f = |k: &str| msg[k].as_str().unwrap_or("").to_string();
                    asker.auth_required(&f("provider"), &f("name"), &f("message"));
                }
            }
            "permission_request" => {
                // Lo que el nodo quiere preguntar va a quien pidió la herramienta; sin él, «no».
                let asker = self.asker(msg["call"].as_str().unwrap_or(""));
                let node = self.clone();
                let ask = Ask {
                    question: format!("{} (en {})", msg["question"].as_str().unwrap_or("¿Lo permito?"), self.device),
                    detail: msg["detail"].as_str().unwrap_or("").to_string(),
                    call: Call { tool: msg["tool"].as_str().unwrap_or("").to_string(), input: json!({}) },
                };
                std::thread::spawn(move || {
                    let allow = asker.is_some_and(|a| a.ask(&ask));
                    node.send(json!({"type": "permission_reply", "id": id, "allow": allow}));
                });
            }
            "pong" => {}
            other => self.send(json!({"type": "error", "id": id, "message": format!("mensaje desconocido: «{other}»")})),
        }
    }

    /// Quien pidió una herramienta corta o encargó una tarea.
    fn asker(&self, call: &str) -> Option<Arc<dyn Sink>> {
        let short = self.calls.lock().unwrap().get(call).map(|(_, a)| a.clone());
        short.or_else(|| self.tasks.asker(call))
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Soltar los canales despierta a quien espera (con «desconectado»).
        self.calls.lock().unwrap().clear();
        self.gens.lock().unwrap().clear();
        let _ = self.out.lock().unwrap().shutdown(std::net::Shutdown::Both);
    }
}

/// `generate_result` → el texto o el error.
pub fn generate_result(msg: &Value) -> Result<String, String> {
    match msg["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(t) => Ok(t.to_string()),
        None => Err(msg["error"]
            .as_str()
            .unwrap_or("el modelo local no ha devuelto texto")
            .to_string()),
    }
}

/// Los nodos conectados de este gateway (de este usuario).
#[derive(Default)]
pub struct Nodes {
    map: Mutex<HashMap<String, Arc<Node>>>,
    /// Las tareas de todos los nodos: siguen aquí aunque el nodo se desconecte y se reconecte.
    tasks: Arc<Tasks>,
}

impl Nodes {
    /// Recoge una tarea sin volver a ejecutarla: espera como mucho `wait_for` a que termine (o hasta
    /// que `stop()`) y devuelve su estado. Funciona aunque su nodo no esté conectado ahora.
    pub fn task(&self, ns: &str, id: &str, wait_for: Duration, stop: &dyn Fn() -> bool) -> Value {
        let id = id.trim();
        if id.is_empty() {
            return json!({"error": "falta_tarea", "detail": "hace falta «tarea»: el id que devolvió ask"});
        }
        // Una tarea de otro nodo no se enseña con este nombre.
        let other = self.tasks.map.lock().unwrap().get(id).is_some_and(|t| t.node != ns);
        if other {
            return json!({"error": "tarea_desconocida", "tarea": id, "detail": format!("{} no tiene ninguna tarea «{id}»", destination(ns))});
        }
        self.tasks
            .wait(id, wait_for, &|| stop() || self.get(ns).is_none());
        let mut v = self.tasks.take(id, &|node| self.get(node).is_some());
        if let Some(o) = v.as_object_mut() {
            o.remove("entregada");
        }
        v
    }

    /// Lo que pregunta un cliente (`task_status`): el estado de una tarea suya, al momento, con
    /// `entregada` (¿ya tenía el resultado el modelo?) cuando ha terminado.
    pub fn task_for_client(&self, id: &str) -> Value {
        self.tasks.take(id.trim(), &|node| self.get(node).is_some())
    }

    /// El cliente para una tarea suya que seguía en marcha (`task_cancel`): se le dice a su nodo y su final
    /// ya no se anuncia. Devuelve su estado.
    pub fn cancel_for_client(&self, id: &str) -> Value {
        let id = id.trim();
        let node = {
            let mut map = self.tasks.map.lock().unwrap();
            map.get_mut(id).filter(|t| matches!(t.state, TaskState::Running)).map(|t| {
                t.delivered = true;
                t.node.clone()
            })
        };
        if let Some(node) = node.and_then(|n| self.get(&n)) {
            node.send(json!({"type": "cancel", "id": id}));
        }
        self.task_for_client(id)
    }

    pub fn get(&self, name: &str) -> Option<Arc<Node>> {
        self.map
            .lock()
            .unwrap()
            .get(name)
            .filter(|n| !n.closed())
            .cloned()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .map
            .lock()
            .unwrap()
            .values()
            .filter(|n| !n.closed())
            .map(|n| n.name.clone())
            .collect();
        names.sort();
        names
    }

    /// Las herramientas de todos los nodos, cada una con su espacio de nombres en `_ns` (el puente
    /// las ofrece como `<nodo>__<herramienta>`), más `status` de los desconectados con tareas.
    pub fn tools(&self) -> Vec<Value> {
        // Cerrojo de nodos y luego (ya suelto) el de tareas: `Tasks::wait` los toma al revés.
        let connected: Vec<Arc<Node>> = {
            let map = self.map.lock().unwrap();
            let mut v: Vec<Arc<Node>> = map.values().filter(|n| !n.closed()).cloned().collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let names: Vec<String> = connected.iter().map(|n| n.name.clone()).collect();
        let mut out: Vec<Value> = connected
            .iter()
            .flat_map(|n| {
                n.tools.iter().map(|t| {
                    let mut t = t.clone();
                    t["_ns"] = n.name.clone().into();
                    t["description"] =
                        format!("[{}] {}", n.device, t["description"].as_str().unwrap_or(""))
                            .into();
                    t
                })
            })
            .collect();
        out.extend(self.offline_status_tools(&names));
        out
    }

    /// `<nodo>__status` de los nodos que no están conectados pero tienen tareas guardadas aquí: así el
    /// modelo puede consultar (y oír «sin_conexion») aunque el PC se haya ido.
    fn offline_status_tools(&self, connected: &[String]) -> Vec<Value> {
        let mut names: Vec<String> = self
            .tasks
            .map
            .lock()
            .unwrap()
            .values()
            .map(|t| t.node.clone())
            .filter(|n| !connected.contains(n))
            .collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .flat_map(|n| {
                tools(&n)
                    .into_iter()
                    .filter(|t| t["name"] == "status")
                    .map(move |mut t| {
                        t["_ns"] = n.clone().into();
                        t["description"] = format!("[{n}, sin conexión ahora] {}", t["description"].as_str().unwrap_or("")).into();
                        t
                    })
            })
            .collect()
    }

    /// Un nodo con modelo local (para el respaldo).
    pub fn with_local_model(&self) -> Option<Arc<Node>> {
        let map = self.map.lock().unwrap();
        let mut found: Vec<&Arc<Node>> = map
            .values()
            .filter(|n| !n.closed() && n.local_model.is_some())
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found.first().map(|n| (*n).clone())
    }

    fn insert(&self, node: Arc<Node>) {
        // Un nodo con el mismo nombre sustituye al anterior (p. ej. tras perder la conexión).
        if let Some(old) = self.map.lock().unwrap().insert(node.name.clone(), node) {
            old.close();
        }
    }

    fn remove(&self, node: &Arc<Node>) {
        let mut map = self.map.lock().unwrap();
        if map.get(&node.name).is_some_and(|n| Arc::ptr_eq(n, node)) {
            map.remove(&node.name);
        }
    }
}

/// Las herramientas que ofrece el nodo (forma MCP). `status` no llega nunca al nodo: la contesta el
/// gateway, que es quien guarda las tareas.
pub fn tools(name: &str) -> Vec<Value> {
    vec![
        json!({"name": "ask", "description": format!("Encarga una tarea al ordenador «{name}» del usuario: la hace el asistente de ese PC con sus programas, archivos, conectores y permisos (lo arriesgado se confirma con el usuario). También puede mirar su pantalla (capturas de ventanas o del escritorio), ver qué apps hay abiertas, abrirlas y señalar cosas al usuario: para cualquier cosa que haya que ver o hacer en ese PC, encárgasela aquí en vez de decir que no puedes. El encargo se confirma al instante con un id y la llamada espera como mucho ~90 s: si la tarea ha terminado devuelve {{estado: \"terminada\", resultado}}; si no, {{estado: \"en_curso\", tarea: <id>}} y la tarea SIGUE en marcha en el PC: no la vuelvas a encargar, recoge el resultado más tarde con {name}__status (o con ask y `tarea`). Para seguir la misma conversación del PC, pasa el `session` que devolvió la vez anterior."),
            "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string", "description": "Qué tiene que hacer, con todo el contexto necesario"},
                "session": {"type": "string", "description": "Sesión anterior para continuarla (opcional)"},
                "tarea": {"type": "string", "description": "Id de una tarea ya encargada: no encarga nada nuevo, espera a esa y devuelve su estado (opcional)"},
                "espera": {"type": "number", "description": "Segundos que espera como mucho antes de contestar «en_curso» (0–90; por defecto 90)"}}, "required": []}}),
        json!({"name": "status", "description": format!("Consulta una tarea ya encargada al ordenador «{name}» sin volver a ejecutarla: devuelve su estado (en_curso, terminada, fallida o sin_conexion), la etapa en la que va y, si ha terminado, el resultado."),
            "inputSchema": {"type": "object", "properties": {"tarea": {"type": "string", "description": "El id que devolvió ask"},
                "espera": {"type": "number", "description": "Segundos que puede esperar a que termine (0–90; por defecto 0: contesta al momento)"}}, "required": ["tarea"]}}),
        json!({"name": "notify", "description": format!("Muestra una notificación en la pantalla del ordenador «{name}»."),
            "inputSchema": {"type": "object", "properties": {"title": {"type": "string"}, "text": {"type": "string"}}, "required": ["text"]}}),
    ]
}

/// Nombre de nodo válido: corto, minúsculas, cifras y guiones; ni `movil` ni el de un conector.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 24
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name != crate::connectors::bridge::DEVICE
        && name != super::browser::NS
        && !name.contains("__")
}

/// Atiende un nodo ya autenticado (tras su `hello`), hasta que se desconecte.
pub fn serve<R: Read>(stream: TcpStream, mut reader: ws::Reader<R>, nodes: &Nodes, hello: &Value) {
    let close = |code: u16, why: &str| {
        let mut s = &stream;
        let _ = ws::write_text(
            &mut s,
            &json!({"type": "error", "message": why}).to_string(),
        );
        let _ = ws::write_close(&mut s, code, why);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    };
    let name = hello["node"].as_str().unwrap_or("pc").trim().to_lowercase();
    if !valid_name(&name) || crate::connectors::load().iter().any(|c| c.name == name) {
        return close(
            4400,
            "nombre de nodo no válido (minúsculas, cifras y guiones; ni «movil» ni el de un conector)",
        );
    }
    let Ok(out) = stream.try_clone() else { return };
    let device = hello["device"]
        .as_str()
        .unwrap_or(&name)
        .chars()
        .take(60)
        .collect::<String>();
    let local_model = hello["local_model"]["name"]
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .map(String::from);
    let node = Arc::new(Node {
        name: name.clone(),
        device: device.clone(),
        tools: super::device::validate(&hello["tools"]),
        local_model,
        out: Mutex::new(out),
        closed: AtomicBool::new(false),
        next: AtomicU64::new(1),
        calls: Mutex::default(),
        tasks: nodes.tasks.clone(),
        gens: Mutex::default(),
    });
    nodes.insert(node.clone());
    eprintln!("jarvis-zero gateway: nodo conectado {name} ({device})");
    node.send(
        json!({"type": "ready", "role": "node", "protocol": super::PROTOCOL, "node": name,
        "tools": node.tools.iter().filter_map(|t| t["name"].as_str()).collect::<Vec<_>>()}),
    );
    loop {
        match reader.next() {
            Ok(ws::Message::Text(t)) => {
                node.handle(&serde_json::from_str::<Value>(&t).unwrap_or_default())
            }
            Ok(ws::Message::Ping(p)) => {
                let mut out = node.out.lock().unwrap();
                let _ = ws::write_frame(&mut *out, ws::PONG, &p, None);
            }
            Ok(ws::Message::Pong | ws::Message::Binary(_)) => {}
            Ok(ws::Message::Close(_)) | Err(_) => break,
        }
        if node.closed() {
            break;
        }
    }
    nodes.remove(&node);
    node.close();
    eprintln!("jarvis-zero gateway: nodo desconectado {name}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_de_nodo() {
        assert!(valid_name("pc") && valid_name("portatil-2"));
        assert!(
            !valid_name("movil")
                && !valid_name("navegador")
                && !valid_name("PC")
                && !valid_name("")
                && !valid_name("a__b")
                && !valid_name("con espacio")
        );
    }

    #[test]
    fn resultado_de_generacion() {
        assert_eq!(
            generate_result(&json!({"text": " hola "})),
            Ok("hola".into())
        );
        assert!(generate_result(&json!({"text": ""})).is_err());
        assert_eq!(
            generate_result(&json!({"error": "sin modelo"})),
            Err("sin modelo".into())
        );
    }
}
