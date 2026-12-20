//! `jarvis-zero node`: este equipo (el PC) como **nodo** de un servidor (JarvisAgents o un gateway de
//! JarvisZero). Se conecta SALIENTE por WebSocket (`wss://` con TLS o `ws://`), con un token de
//! dispositivo, y ofrece:
//!
//! - sus herramientas: `ask` (le encarga una tarea al JarvisZero de este PC, con sus programas, sus
//!   permisos y su política; lo que haya que confirmar se pregunta a quien hizo la petición) y `notify`
//!   (una notificación en pantalla);
//! - su modelo local (`[local]`), para el respaldo cuando fallan los modelos del servidor
//!   (`generate_request` → `generate_result`).
//!
//! Se reconecta solo si se corta. Protocolo en el README (v2, `hello.role = "node"`).

use crate::agent::{Agent, Session};
use crate::config::Config;
use crate::engine::{Out, Sink, terminate};
use crate::gate::Ask;
use crate::gateway::ws;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Dirección del servidor ya separada.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// Ruta del WebSocket (`/ws` por defecto).
    pub path: String,
}

impl ServerUrl {
    /// Acepta `wss://`, `ws://`, `https://` y `http://` (sin ruta: `/ws`).
    pub fn parse(url: &str) -> Option<ServerUrl> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let tls = match scheme.to_lowercase().as_str() {
            "wss" | "https" => true,
            "ws" | "http" => false,
            _ => return None,
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !authority.starts_with('[') || h.ends_with(']') => {
                (h.trim_matches(['[', ']']), p.parse().ok()?)
            }
            _ => (
                authority.trim_matches(['[', ']']),
                if tls { 443 } else { 80 },
            ),
        };
        if host.is_empty() {
            return None;
        }
        let path = if path.is_empty() || path == "/" {
            "/ws".to_string()
        } else {
            path.to_string()
        };
        Some(ServerUrl {
            tls,
            host: host.to_string(),
            port,
            path,
        })
    }

    /// La base HTTP(S) (para `/auth/…`).
    pub fn http_base(&self) -> String {
        let default = if self.tls { 443 } else { 80 };
        let port = if self.port == default {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!(
            "{}://{}{port}",
            if self.tls { "https" } else { "http" },
            self.host
        )
    }
}

// ─────────────────────────── Transporte ───────────────────────────

/// Lectura desde lo que va llegando por un canal (lo llena el hilo que tiene el socket).
pub struct ChanReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Un hilo es dueño del socket (con o sin TLS): manda lo que llegue por el canal y deja lo leído en
/// el lector. Así se puede leer y escribir a la vez también con TLS.
fn pump<S: Read + Write + Send + 'static>(mut s: S) -> (Sender<Vec<u8>>, ChanReader) {
    let (out_tx, out_rx) = channel::<Vec<u8>>();
    let (in_tx, in_rx) = channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            loop {
                match out_rx.try_recv() {
                    Ok(data) => {
                        if s.write_all(&data).and_then(|_| s.flush()).is_err() {
                            return;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if in_tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return,
            }
        }
    });
    (
        out_tx,
        ChanReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        },
    )
}

// rustls 0.23.4x marca como obsoleto ring sin poscuántico; es el proveedor que ya trae ureq.
#[allow(deprecated)]
fn tls_config() -> io::Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // El proveedor criptográfico es el único compilado (ring, el mismo que usa ureq).
    Ok(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// Lee la cabecera de la respuesta HTTP byte a byte (para no comerse nada del WebSocket).
fn read_head(r: &mut impl Read) -> io::Result<String> {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if r.read(&mut b)? == 0 {
            return Err(io::Error::other("el servidor ha cerrado la conexión"));
        }
        head.push(b[0]);
        if head.len() > 16 * 1024 {
            return Err(io::Error::other("cabecera demasiado grande"));
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// Un WebSocket de cliente ya abierto: escritor (marcos enmascarados) y lector de mensajes.
pub struct Client {
    pub out: Sender<Vec<u8>>,
    pub reader: ws::Reader<ChanReader>,
}

fn rand_mask() -> [u8; 4] {
    static N: AtomicU64 = AtomicU64::new(0x9e37_79b9);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let x = N.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
        ^ t.wrapping_mul(0x2545_f491_4f6c_dd1d);
    (x as u32).to_le_bytes()
}

/// Manda un mensaje JSON por un WebSocket de cliente (enmascarado, como manda la RFC).
pub fn send(out: &Sender<Vec<u8>>, v: &Value) -> bool {
    let mut frame = Vec::new();
    if ws::write_frame(
        &mut frame,
        ws::TEXT,
        v.to_string().as_bytes(),
        Some(rand_mask()),
    )
    .is_err()
    {
        return false;
    }
    out.send(frame).is_ok()
}

/// Abre el WebSocket (con TLS si es `wss://`).
pub fn connect(url: &ServerUrl) -> io::Result<Client> {
    let tcp = TcpStream::connect((url.host.as_str(), url.port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    let _ = tcp.set_nodelay(true);
    let key = crate::connectors::oauth::random(16);
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: jarvis-zero-node\r\n\r\n",
        url.path, url.host
    );
    let check = |head: &str| -> io::Result<()> {
        if !head.starts_with("HTTP/1.1 101") || !head.contains(&ws::accept_key(&key)) {
            return Err(io::Error::other(format!(
                "el servidor no ha aceptado el WebSocket: {}",
                head.lines().next().unwrap_or("")
            )));
        }
        Ok(())
    };
    let (out, reader) = if url.tls {
        let name = rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|e| io::Error::other(e.to_string()))?;
        let conn = rustls::ClientConnection::new(tls_config()?, name)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        check(&read_head(&mut stream)?)?;
        stream
            .sock
            .set_read_timeout(Some(Duration::from_millis(50)))?;
        pump(stream)
    } else {
        let mut stream = tcp;
        stream.write_all(request.as_bytes())?;
        check(&read_head(&mut stream)?)?;
        stream.set_read_timeout(Some(Duration::from_millis(50)))?;
        pump(stream)
    };
    Ok(Client {
        out,
        reader: ws::Reader::new(reader, false),
    })
}

// ─────────────────────────── El nodo ───────────────────────────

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

/// El modelo local que se anuncia (si hay uno utilizable).
pub fn local_model(cfg: &Config) -> Option<String> {
    crate::local::configured(&cfg.local).then(|| {
        let m = &cfg.local.model;
        std::path::Path::new(m)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| m.clone())
    })
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
}

/// El `hello` del nodo.
pub fn hello(token: &str, name: &str, cfg: &Config) -> Value {
    let device = hostname().unwrap_or_else(|| name.to_string());
    let mut h = json!({"type": "hello", "token": token, "protocol": 2, "role": "node", "node": name, "device": device, "tools": tools(name)});
    if let Some(m) = local_model(cfg) {
        h["local_model"] = json!({"name": m});
    }
    h
}

/// La etapa de una tarea, en palabras del usuario, según la herramienta que va a usar el asistente
/// del PC («Revisando archivos…», «Compilando…»).
pub fn stage_for(tool: &str, input: &Value) -> String {
    let short = tool.strip_prefix("mcp__conectores__").unwrap_or(tool);
    if let Some((connector, _)) = short.split_once("__") {
        return format!("Usando {connector}…");
    }
    let command = input["command"]
        .as_str()
        .or(input["cmd"].as_str())
        .unwrap_or("")
        .to_lowercase();
    let stage = match short.to_lowercase().as_str() {
        "read" | "glob" | "grep" | "ls" | "notebookread" | "view" | "read_file" | "list_files"
        | "list_dir" | "list_directory" | "search_files" | "find_files" => "Revisando archivos…",
        "edit" | "write" | "multiedit" | "notebookedit" | "apply_patch" | "write_file"
        | "edit_file" | "replace" | "create_file" => "Editando archivos…",
        "websearch" | "web_search" | "webfetch" | "web_fetch" | "fetch" | "google_search" => {
            "Buscando en internet…"
        }
        "task" | "agent" => "Repartiendo el trabajo…",
        "todowrite" | "todoread" | "update_plan" => "Planificando…",
        "bash" | "shell" | "exec" | "exec_command" | "run_shell_command" | "local_shell"
        | "run_command" => command_stage(&command),
        _ if !command.is_empty() => command_stage(&command),
        _ => return format!("Usando {short}…"),
    };
    stage.to_string()
}

/// La orden de verdad dentro de `bash -lc "…"`/`/usr/bin/zsh -lc '…'` (así las lanza Codex).
fn unwrap_shell(command: &str) -> &str {
    let c = command.trim();
    for flag in [" -lc ", " -c "] {
        if let Some((shell, rest)) = c.split_once(flag) {
            let shell = shell.rsplit('/').next().unwrap_or(shell);
            if matches!(shell, "bash" | "zsh" | "sh" | "fish" | "dash") {
                return rest.trim().trim_matches(|q| q == '"' || q == '\'');
            }
        }
    }
    c
}

fn command_stage(command: &str) -> &'static str {
    let command = unwrap_shell(command);
    let words: Vec<&str> = command
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_' || c == '+'))
        .filter(|w| !w.is_empty())
        .collect();
    let has = |w: &str| words.contains(&w);
    let pair = |a: &str, bs: &[&str]| words.windows(2).any(|p| p[0] == a && bs.contains(&p[1]));
    let starts = |prefixes: &[&str]| words.iter().any(|w| prefixes.iter().any(|p| w.starts_with(p)));
    if ["test", "tests", "pytest", "jest", "vitest", "ctest"]
        .iter()
        .any(|w| has(w))
        || starts(&["prueba"])
    {
        "Ejecutando pruebas…"
    } else if pair("cargo", &["build", "b", "check", "clippy"])
        || pair("go", &["build"])
        || pair("npm", &["run"]) && has("build")
        || ["make", "cmake", "ninja", "meson", "gradle", "gradlew", "mvn", "tsc", "gcc", "g++", "clang", "rustc", "javac"]
            .iter()
            .any(|w| has(w))
        || starts(&["compil"])
    {
        "Compilando…"
    } else if pair("cargo", &["install", "add", "update"])
        || ["npm", "pnpm", "yarn", "pip", "pip3", "dnf", "apt", "flatpak", "brew"]
            .iter()
            .any(|m| pair(m, &["install", "i", "add"]))
        || starts(&["instal"])
    {
        "Instalando dependencias…"
    } else if words.first() == Some(&"git") || command.contains("&& git ") || command.contains("; git ") {
        "Usando git…"
    } else if has("curl") || has("wget") {
        "Descargando…"
    } else if ["ls", "find", "cat", "head", "tail", "grep", "rg", "tree", "wc", "fd", "stat", "du", "sed", "less", "awk"]
        .iter()
        .any(|w| words.first() == Some(w))
        // Descripciones del modelo: «Buscar cómo…», «Leer instrucciones…».
        || ["buscar", "busca", "leer", "lee", "revisar", "revisa", "mirar", "mira", "listar", "ver", "comprobar", "consultar"]
            .iter()
            .any(|w| words.first() == Some(w))
    {
        "Revisando archivos…"
    } else {
        "Ejecutando órdenes…"
    }
}

/// Una tarea (`ask`) en marcha en este PC.
struct Running {
    pid: Arc<AtomicI32>,
    cancelled: Arc<AtomicBool>,
    /// La etapa que se cuenta en la señal de actividad.
    stage: Arc<Mutex<String>>,
    /// El principio de lo que se ha pedido y desde cuándo (segundos Unix), para el aviso local.
    task: String,
    since: f64,
}

/// Archivo con las tareas que otro dispositivo (el móvil, vía el servidor) está haciendo en este PC
/// ahora mismo. Lo lee la interfaz de Jarvis para avisar de que el PC se está usando desde fuera; si
/// no hay ninguna, no existe.
pub fn remote_use_path() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("jarvis-zero-remoto-prueba-{}.json", std::process::id()));
    }
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("jarvis-zero-remoto.json")
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// La etapa de una tarea recién llegada.
const PREPARING: &str = "Preparando la tarea…";
/// Cuánto se guarda el resultado de una tarea para reenviarlo tras una reconexión.
const RESULT_RETENTION: Duration = Duration::from_secs(6 * 60 * 60);
/// Cada cuánto sale la señal de actividad (con las etapas de lo que esté en marcha).
const HEARTBEAT: Duration = Duration::from_secs(5);

/// Lo que dura más que una conexión: las tareas siguen aunque se corte, sus preguntas y avisos salen
/// por la conexión que haya en cada momento y sus resultados se reenvían al reconectar.
pub struct Work {
    out: Mutex<Option<Sender<Vec<u8>>>>,
    cfg: Config,
    next: AtomicU64,
    asks: Mutex<HashMap<String, Sender<bool>>>,
    running: Mutex<HashMap<String, Running>>,
    /// Herramientas cortas en marcha (para poder cancelarlas).
    calls: Mutex<HashMap<String, (Arc<AtomicI32>, Arc<AtomicBool>)>>,
    /// Resultados de tareas ya terminadas: id → (cuándo, `tool_result`).
    finished: Mutex<HashMap<String, (Instant, Value)>>,
}

impl Work {
    pub fn new(cfg: Config) -> Arc<Work> {
        // Lo que quedase de una ejecución anterior ya no está en marcha.
        let _ = std::fs::remove_file(remote_use_path());
        Arc::new(Work {
            out: Mutex::default(),
            cfg,
            next: AtomicU64::new(1),
            asks: Mutex::default(),
            running: Mutex::default(),
            calls: Mutex::default(),
            finished: Mutex::default(),
        })
    }

    /// Manda por la conexión actual (si la hay).
    fn send(&self, v: Value) -> bool {
        match &*self.out.lock().unwrap() {
            Some(out) => send(out, &v),
            None => false,
        }
    }

    /// La señal de actividad: un `ping` y la etapa de cada tarea en marcha.
    fn heartbeat(&self) -> bool {
        // El aviso local se refresca aunque no haya conexión: la interfaz descarta uno sin refrescar.
        if !self.running.lock().unwrap().is_empty() {
            self.publish();
        }
        if !self.send(json!({"type": "ping"})) {
            return false;
        }
        let stages: Vec<(String, String)> = self
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|(id, r)| (id.clone(), r.stage.lock().unwrap().clone()))
            .collect();
        for (id, stage) in stages {
            self.send(json!({"type": "progress", "call": id, "stage": stage}));
        }
        true
    }

    /// Escribe (o borra) el aviso local de las tareas en marcha.
    fn publish(&self) {
        let tasks: Vec<Value> = self
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|(id, r)| json!({"id": id, "tarea": r.task, "etapa": *r.stage.lock().unwrap(), "desde": r.since}))
            .collect();
        let path = remote_use_path();
        if tasks.is_empty() {
            let _ = std::fs::remove_file(path);
        } else {
            let _ = write_private(&path, &json!({"tareas": tasks, "t": unix_now()}).to_string());
        }
    }

    /// Tras reconectar: los resultados que quizá no llegaron (el servidor ignora los repetidos).
    fn resend_finished(&self) {
        let pending: Vec<Value> = {
            let mut finished = self.finished.lock().unwrap();
            finished.retain(|_, (at, _)| at.elapsed() < RESULT_RETENTION);
            finished.values().map(|(_, m)| m.clone()).collect()
        };
        for m in pending {
            self.send(m);
        }
    }
}

/// Lo que sale del asistente del PC mientras hace una tarea: avisos y etapas al servidor, preguntas
/// reenviadas.
struct NodeSink {
    work: Arc<Work>,
    call: String,
    texts: Mutex<Vec<String>>,
    cancelled: Arc<AtomicBool>,
    stage: Arc<Mutex<String>>,
}

impl NodeSink {
    /// Cambia la etapa y, si es otra, la cuenta ya (sin esperar a la próxima señal).
    fn set_stage(&self, stage: &str) {
        let changed = {
            let mut current = self.stage.lock().unwrap();
            let changed = *current != stage;
            *current = stage.to_string();
            changed
        };
        if changed {
            self.work
                .send(json!({"type": "progress", "call": self.call, "stage": stage}));
            self.work.publish();
        }
    }
}

impl Sink for NodeSink {
    fn emit(&self, out: Out) {
        let text = match out {
            Out::Text(t) => {
                self.texts.lock().unwrap().push(t);
                // Un texto suele ser intermedio («espero a que termine…»): se queda la etapa de la
                // última herramienta, que sigue siendo lo que se está haciendo.
                if *self.stage.lock().unwrap() == PREPARING {
                    self.set_stage("Trabajando en la tarea…");
                }
                return;
            }
            Out::Tool { name, input } => {
                self.set_stage(&stage_for(&name, &input));
                crate::gateway::session::tool_info(&name, &input)
            }
            Out::Notice(t) => t,
            Out::Error(e) => format!("Error: {e}"),
            Out::Session(_) => return,
        };
        self.work
            .send(json!({"type": "info", "call": self.call, "text": text}));
    }

    fn ask(&self, ask: &Ask) -> bool {
        if self.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let qid = format!("q{}", self.work.next.fetch_add(1, Ordering::SeqCst));
        let (tx, rx) = channel();
        self.work.asks.lock().unwrap().insert(qid.clone(), tx);
        let previous = self.stage.lock().unwrap().clone();
        self.set_stage("Esperando tu confirmación…");
        let sent = self.work.send(json!({"type": "permission_request", "id": qid, "call": self.call, "question": ask.question,
            "detail": ask.detail, "tool": ask.call.tool, "timeout": self.work.cfg.confirm_seconds}));
        // Sin conexión no hay a quién preguntar: es «no».
        let allow = sent
            && rx
                .recv_timeout(Duration::from_secs(self.work.cfg.confirm_seconds + 15))
                .unwrap_or(false);
        self.work.asks.lock().unwrap().remove(&qid);
        self.set_stage(&previous);
        allow
    }
}

const NODE_NOTE: &str = "Te llega una tarea del asistente de Jarvis que corre en el servidor del usuario (el usuario \
no está necesariamente delante de este ordenador). Hazla en este ordenador y responde con el resultado, claro y \
breve, para que el otro asistente se lo pueda contar.";

/// Ejecuta una herramienta del nodo.
fn run_tool(
    work: &Arc<Work>,
    call: &str,
    name: &str,
    args: &Value,
    pid: Arc<AtomicI32>,
    cancelled: Arc<AtomicBool>,
    stage: Arc<Mutex<String>>,
) -> Value {
    match name {
        "notify" => {
            let title = args["title"].as_str().unwrap_or("Jarvis");
            let text = args["text"].as_str().unwrap_or("");
            match std::process::Command::new("notify-send")
                .args([title, text])
                .status()
            {
                Ok(s) if s.success() => json!({"ok": true}),
                Ok(s) => json!({"error": "notify-send", "detail": format!("ha terminado con {s}")}),
                Err(e) => json!({"error": "notify-send", "detail": e.to_string()}),
            }
        }
        "ask" => {
            let prompt = args["prompt"].as_str().unwrap_or("").trim();
            if prompt.is_empty() {
                return json!({"error": "falta_prompt", "detail": "hace falta «prompt»"});
            }
            let cfg = &work.cfg;
            let workspace = Some(PathBuf::from(crate::config::expand_home(
                &cfg.gateway.workspace,
            )))
            .filter(|p| p.is_absolute() && p.is_dir())
            .unwrap_or_else(crate::config::home);
            let mut session = args["session"]
                .as_str()
                .and_then(Session::load)
                .filter(|s| s.cwd.is_dir())
                .unwrap_or_else(|| Session::new(workspace));
            if session.transcript.is_empty() {
                session.system = [cfg.system_prompt.trim(), NODE_NOTE]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n\n");
            }
            let sink = Arc::new(NodeSink {
                work: work.clone(),
                call: call.to_string(),
                texts: Mutex::default(),
                cancelled: cancelled.clone(),
                stage,
            });
            let agent = Agent { cfg: cfg.clone() };
            let result = agent.prompt(&mut session, prompt, sink.clone(), &pid, &cancelled);
            let text = sink.texts.lock().unwrap().join("\n\n");
            match result {
                _ if cancelled.load(Ordering::SeqCst) => {
                    json!({"error": "cancelado", "detail": "se ha cancelado la tarea", "text": text, "session": session.id})
                }
                Ok(()) => json!({"text": text, "session": session.id, "brain": session.current}),
                Err(e) => json!({"error": "fallo", "detail": e, "session": session.id}),
            }
        }
        other => {
            json!({"error": "desconocida", "detail": format!("este equipo no tiene la herramienta «{other}»")})
        }
    }
}

/// Un mensaje del servidor.
fn handle(work: &Arc<Work>, msg: Value) {
    let id = msg["id"].as_str().unwrap_or("").to_string();
    match msg["type"].as_str().unwrap_or("") {
        "tool_call" => {
            let name = msg["name"].as_str().unwrap_or("").to_string();
            let (pid, cancelled) = (
                Arc::new(AtomicI32::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let stage = Arc::new(Mutex::new(PREPARING.to_string()));
            if name == "ask" {
                // La misma tarea dos veces (p. ej. reenviada tras un corte): no se repite.
                if work.running.lock().unwrap().contains_key(&id) {
                    return;
                }
                if let Some((_, done)) = work.finished.lock().unwrap().get(&id).cloned() {
                    work.send(done);
                    return;
                }
                work.running.lock().unwrap().insert(
                    id.clone(),
                    Running {
                        pid: pid.clone(),
                        cancelled: cancelled.clone(),
                        stage: stage.clone(),
                        task: msg["args"]["prompt"].as_str().unwrap_or("").trim().chars().take(120).collect(),
                        since: unix_now(),
                    },
                );
                work.publish();
            } else {
                work.calls
                    .lock()
                    .unwrap()
                    .insert(id.clone(), (pid.clone(), cancelled.clone()));
            }
            let work = work.clone();
            std::thread::spawn(move || {
                eprintln!("jarvis-zero node: {name} ({id})");
                let result = run_tool(&work, &id, &name, &msg["args"], pid, cancelled, stage);
                let reply = json!({"type": "tool_result", "id": id, "result": result});
                if name == "ask" {
                    // Primero se guarda (por si la conexión se ha cortado) y luego se deja de contar
                    // como en marcha.
                    work.finished
                        .lock()
                        .unwrap()
                        .insert(id.clone(), (Instant::now(), reply.clone()));
                    work.running.lock().unwrap().remove(&id);
                    work.publish();
                    eprintln!("jarvis-zero node: tarea {id} terminada");
                } else {
                    work.calls.lock().unwrap().remove(&id);
                }
                if !work.send(reply) {
                    eprintln!("jarvis-zero node: sin conexión; el resultado de {id} se mandará al reconectar");
                }
            });
        }
        "cancel" => {
            let running = work
                .running
                .lock()
                .unwrap()
                .get(&id)
                .map(|r| (r.pid.clone(), r.cancelled.clone()));
            let short = work.calls.lock().unwrap().get(&id).cloned();
            if let Some((pid, cancelled)) = running.or(short) {
                cancelled.store(true, Ordering::SeqCst);
                terminate(pid.load(Ordering::SeqCst));
            }
        }
        "permission_reply" => {
            if let Some(tx) = work.asks.lock().unwrap().remove(&id) {
                let _ = tx.send(msg["allow"] == true);
            }
        }
        "generate_request" => {
            let work = work.clone();
            std::thread::spawn(move || {
                let messages = msg["messages"].as_array().cloned().unwrap_or_default();
                let reply = match crate::local::chat(&work.cfg.local, "", &messages) {
                    Ok(text) => json!({"type": "generate_result", "id": id, "text": text}),
                    Err(e) => json!({"type": "generate_result", "id": id, "error": e}),
                };
                work.send(reply);
            });
        }
        "ping" => {
            work.send(json!({"type": "pong"}));
        }
        "pong" | "ready" => {}
        "error" => eprintln!(
            "jarvis-zero node: el servidor dice: {}",
            msg["message"].as_str().unwrap_or("")
        ),
        other => eprintln!("jarvis-zero node: mensaje desconocido «{other}»"),
    }
}

/// Por qué ha terminado una conexión.
pub enum Ended {
    /// Se ha cortado: se vuelve a intentar.
    Retry(String),
    /// El token no vale (o el servidor no acepta el nodo): no tiene sentido reintentar.
    Fatal(String),
}

/// Una conexión, hasta que se corte. Lo que esté en marcha en `work` sigue aunque se corte.
pub fn session(url: &ServerUrl, token: &str, name: &str, work: &Arc<Work>) -> Ended {
    let mut client = match connect(url) {
        Ok(c) => c,
        Err(e) => return Ended::Retry(e.to_string()),
    };
    send(&client.out, &hello(token, name, &work.cfg));
    match client.reader.next() {
        Ok(ws::Message::Text(t)) => {
            let v: Value = serde_json::from_str(&t).unwrap_or_default();
            if v["type"] != "ready" {
                return Ended::Fatal(
                    v["message"]
                        .as_str()
                        .unwrap_or("el servidor no ha aceptado el nodo")
                        .to_string(),
                );
            }
            eprintln!(
                "jarvis-zero node: conectado a {} como «{name}»",
                url.http_base()
            );
        }
        Ok(ws::Message::Close(Some(4401))) => {
            return Ended::Fatal(
                "el token no vale (vuelve a entrar con «jarvis-zero node login»)".into(),
            );
        }
        Ok(ws::Message::Close(code)) => {
            return Ended::Fatal(format!("el servidor ha cerrado la conexión ({code:?})"));
        }
        Ok(other) => return Ended::Retry(format!("respuesta inesperada: {other:?}")),
        Err(e) => return Ended::Retry(e.to_string()),
    }
    *work.out.lock().unwrap() = Some(client.out.clone());
    let running = work.running.lock().unwrap().len();
    if running > 0 {
        eprintln!("jarvis-zero node: {running} tarea(s) siguen en marcha tras reconectar");
    }
    work.resend_finished();
    // La señal de actividad (cada 5 s) mantiene vivo el WebSocket mientras una tarea trabaja (los
    // túneles y proxies cortan las conexiones calladas) y lleva la etapa de cada tarea.
    let alive = Arc::new(AtomicBool::new(true));
    {
        let (work, alive) = (work.clone(), alive.clone());
        std::thread::spawn(move || {
            while alive.load(Ordering::SeqCst) {
                std::thread::sleep(HEARTBEAT);
                if !alive.load(Ordering::SeqCst) || !work.heartbeat() {
                    break;
                }
            }
        });
    }
    let why = loop {
        match client.reader.next() {
            Ok(ws::Message::Text(t)) => handle(work, serde_json::from_str(&t).unwrap_or_default()),
            Ok(ws::Message::Ping(p)) => {
                let mut frame = Vec::new();
                let _ = ws::write_frame(&mut frame, ws::PONG, &p, Some(rand_mask()));
                let _ = client.out.send(frame);
            }
            Ok(ws::Message::Close(Some(4401))) => {
                break Ended::Fatal("el dispositivo se ha revocado".into());
            }
            Ok(ws::Message::Close(c)) => break Ended::Retry(format!("cerrada ({c:?})")),
            Ok(_) => {}
            Err(e) => break Ended::Retry(e.to_string()),
        }
    };
    alive.store(false, Ordering::SeqCst);
    *work.out.lock().unwrap() = None;
    // Las tareas siguen: su resultado se manda al reconectar. Las preguntas pendientes no tienen ya
    // a quién llegar: se contestan «no».
    for (_, tx) in work.asks.lock().unwrap().drain() {
        let _ = tx.send(false);
    }
    if let Ended::Fatal(_) = why {
        // Con el dispositivo revocado no hay a quién entregar nada: se para todo.
        for r in work.running.lock().unwrap().values() {
            r.cancelled.store(true, Ordering::SeqCst);
            terminate(r.pid.load(Ordering::SeqCst));
        }
    }
    why
}

// ─────────────────────────── Línea de órdenes ───────────────────────────

fn token_path() -> PathBuf {
    crate::config::config_path().with_file_name("node-token")
}

fn server_path() -> PathBuf {
    crate::config::config_path().with_file_name("node-server")
}

/// Escribe un archivo solo legible por el usuario (0600), aparte y renombrando.
pub fn write_private(path: &std::path::Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new();
    f.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o600);
    f.open(&tmp)?.write_all(text.as_bytes())?;
    std::fs::rename(tmp, path)
}

/// Pide una contraseña sin que se vea al escribirla (si hay terminal).
pub fn read_password(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let fd = libc::STDIN_FILENO;
    // SAFETY: termios de la entrada estándar; se restaura antes de volver.
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    let tty = unsafe { libc::tcgetattr(fd, &mut old) } == 0;
    if tty {
        let mut quiet = old;
        quiet.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
    }
    let mut line = String::new();
    let r = io::stdin().lock().read_line(&mut line);
    if tty {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
        eprintln!();
    }
    r?;
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

/// `POST` con JSON; devuelve el cuerpo JSON o el mensaje de error del servidor.
fn post(url: &str, body: &Value) -> Result<Value, String> {
    match ureq::post(url)
        .timeout(Duration::from_secs(20))
        .send_json(body.clone())
    {
        Ok(r) => r.into_json().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(code, r)) => {
            let v: Value = r.into_json().unwrap_or_default();
            Err(v["error"]["message"]
                .as_str()
                .or(v["error"].as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("status {code}")))
        }
        Err(e) => Err(e.to_string()),
    }
}

const HELP: &str = "Uso: jarvis-zero node login --server <url> --user <usuario> [--device <nombre>]
       jarvis-zero node pair --server <url> --code <código> [--device <nombre>]
       jarvis-zero node [--server <url>] [--token <token> | --token-file <archivo>] [--name pc]

  login/pair guardan el token de dispositivo en ~/.config/jarvis-zero/node-token (0600) y la dirección
  del servidor en node-server. Después basta «jarvis-zero node».
  --name: el nombre del equipo para el servidor (sus herramientas salen como <nombre>__ask…; por defecto «pc»).
  La dirección puede ser wss://servidor (con TLS, p. ej. detrás de un túnel) o ws://IP:puerto en casa.";

/// `jarvis-zero node …`.
pub fn command(args: &[String]) -> i32 {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let server = value("--server")
        .or_else(|| {
            std::fs::read_to_string(server_path())
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty());
    let device = value("--device")
        .or_else(hostname)
        .unwrap_or_else(|| "PC".into());
    let fail = |msg: String| {
        eprintln!("jarvis-zero node: {msg}");
        1
    };
    let parsed = server.as_deref().and_then(ServerUrl::parse);
    let save = |url: &ServerUrl, reply: Result<Value, String>| -> i32 {
        match reply {
            Ok(v) if v["token"].as_str().is_some_and(|t| t.len() >= 16) => {
                let saved = write_private(
                    &token_path(),
                    &format!("{}\n", v["token"].as_str().unwrap_or("")),
                )
                .and_then(|_| {
                    write_private(
                        &server_path(),
                        &format!("{}\n", server.as_deref().unwrap_or("")),
                    )
                });
                if let Err(e) = saved {
                    return fail(format!("no se pudo guardar el token: {e}"));
                }
                println!(
                    "Listo: dispositivo «{device}» de {} en {}. Arráncalo con «jarvis-zero node».",
                    v["user"].as_str().unwrap_or("?"),
                    url.http_base()
                );
                0
            }
            Ok(v) => fail(format!("respuesta inesperada: {v}")),
            Err(e) => fail(e),
        }
    };
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            0
        }
        Some("login") => {
            let (Some(url), Some(user)) = (parsed.clone(), value("--user")) else {
                return fail(format!("faltan --server o --user\n\n{HELP}"));
            };
            let password = match read_password(&format!("Contraseña de {user}: ")) {
                Ok(p) => p,
                Err(e) => return fail(e.to_string()),
            };
            save(
                &url,
                post(
                    &format!("{}/auth/login", url.http_base()),
                    &json!({"user": user, "password": password, "device_name": device, "kind": "node"}),
                ),
            )
        }
        Some("pair") => {
            let (Some(url), Some(code)) = (parsed.clone(), value("--code")) else {
                return fail(format!("faltan --server o --code\n\n{HELP}"));
            };
            save(
                &url,
                post(
                    &format!("{}/auth/pair", url.http_base()),
                    &json!({"code": code, "device_name": device, "kind": "node"}),
                ),
            )
        }
        _ => {
            let Some(url) = parsed else {
                return fail(format!(
                    "falta --server (o «jarvis-zero node login» antes)\n\n{HELP}"
                ));
            };
            let token = value("--token")
                .or_else(|| std::env::var("JARVIS_NODE_TOKEN").ok())
                .or_else(|| {
                    std::fs::read_to_string(
                        value("--token-file")
                            .map(PathBuf::from)
                            .unwrap_or_else(token_path),
                    )
                    .ok()
                })
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            let Some(token) = token else {
                return fail(
                    "no hay token: «jarvis-zero node login --server … --user …» o --token".into(),
                );
            };
            let name = value("--name")
                .unwrap_or_else(|| "pc".into())
                .to_lowercase();
            if !crate::gateway::nodes::valid_name(&name) {
                return fail(format!(
                    "nombre no válido «{name}» (minúsculas, cifras y guiones)"
                ));
            }
            let work = Work::new(crate::config::load());
            let mut wait = 2u64;
            loop {
                let started = Instant::now();
                let ended = session(&url, &token, &name, &work);
                if started.elapsed() > Duration::from_secs(30) {
                    // Estaba conectado: tras un corte se vuelve a intentar enseguida.
                    wait = 2;
                }
                match ended {
                    Ended::Fatal(why) => return fail(why),
                    Ended::Retry(why) => {
                        eprintln!("jarvis-zero node: sin conexión ({why}); reintento en {wait} s");
                        std::thread::sleep(Duration::from_secs(wait));
                        wait = (wait * 2).min(60);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn las_etapas_salen_de_lo_que_hace_el_asistente() {
        let st = |tool: &str, input: Value| stage_for(tool, &input);
        assert_eq!(st("Read", json!({"file_path": "/a"})), "Revisando archivos…");
        assert_eq!(st("Grep", json!({})), "Revisando archivos…");
        assert_eq!(st("Edit", json!({})), "Editando archivos…");
        assert_eq!(st("Bash", json!({"command": "cargo build --release"})), "Compilando…");
        assert_eq!(st("Bash", json!({"command": "cd x && make -j8"})), "Compilando…");
        assert_eq!(st("Bash", json!({"command": "cargo test --lib"})), "Ejecutando pruebas…");
        assert_eq!(st("Bash", json!({"command": "npm install"})), "Instalando dependencias…");
        assert_eq!(st("Bash", json!({"command": "git status"})), "Usando git…");
        assert_eq!(st("Bash", json!({"command": "ls -la ~/Descargas"})), "Revisando archivos…");
        assert_eq!(st("Bash", json!({"command": "sleep 60"})), "Ejecutando órdenes…");
        assert_eq!(st("exec_command", json!({"cmd": "cargo check"})), "Compilando…");
        assert_eq!(st("WebSearch", json!({})), "Buscando en internet…");
        assert_eq!(st("mcp__conectores__notion__search", json!({})), "Usando notion…");
        assert_eq!(st("Rara", json!({})), "Usando Rara…");
        // La descripción que da el modelo, en castellano.
        assert_eq!(st("Bash", json!({"command": "Compilar el proyecto en release"})), "Compilando…");
        assert_eq!(st("Bash", json!({"command": "Ejecutar las pruebas"})), "Ejecutando pruebas…");
        // Avisos reales del servidor (Codex envuelve las órdenes en el shell).
        assert_eq!(st("Bash", json!({"command": "/usr/bin/zsh -lc \"grep -RIn --exclude-dir=.git -E 'pipe' .\""})), "Revisando archivos…");
        assert_eq!(st("Bash", json!({"command": "/usr/bin/zsh -lc \"sed -n '1,230p' src/audio/speaker.rs\""})), "Revisando archivos…");
        assert_eq!(st("Bash", json!({"command": "bash -lc 'cargo build --release'"})), "Compilando…");
        assert_eq!(st("Bash", json!({"command": "Buscar cómo funciona la pizarra en Jarvis"})), "Revisando archivos…");
        assert_eq!(st("Bash", json!({"command": "Leer instrucciones de la pizarra"})), "Revisando archivos…");
        assert_eq!(st("Bash", json!({"command": "Mostrar en la pizarra la presentación sobre Nvidia"})), "Ejecutando órdenes…");
        // «latest» no es una prueba.
        assert_eq!(st("Bash", json!({"command": "echo latest"})), "Ejecutando órdenes…");
    }

    #[test]
    fn sin_conexion_la_senal_no_sale_y_las_tareas_siguen() {
        let work = Work::new(crate::config::parse(""));
        assert!(!work.heartbeat());
        let (tx, rx) = channel();
        *work.out.lock().unwrap() = Some(tx);
        work.running.lock().unwrap().insert("a|t1".into(), Running {
            pid: Arc::default(), cancelled: Arc::default(), stage: Arc::new(Mutex::new("Compilando…".into())),
            task: "compila Jarvis".into(), since: 1.0,
        });
        assert!(work.heartbeat());
        // Mientras dura, la interfaz del PC puede avisar de que se está usando desde fuera.
        let aviso: Value = serde_json::from_str(&std::fs::read_to_string(remote_use_path()).unwrap()).unwrap();
        assert_eq!(aviso["tareas"][0]["etapa"], "Compilando…");
        assert_eq!(aviso["tareas"][0]["tarea"], "compila Jarvis");
        // Un ping y una etapa (tramas enmascaradas: se comprueba que salen dos).
        assert_eq!(rx.try_iter().count(), 2);
        // Un `ask` repetido con el mismo id no se vuelve a lanzar.
        handle(&work, json!({"type": "tool_call", "id": "a|t1", "name": "ask", "args": {"prompt": "x"}}));
        assert_eq!(work.running.lock().unwrap().len(), 1);
        assert_eq!(rx.try_iter().count(), 0);
        work.running.lock().unwrap().clear();
        work.publish();
        assert!(!remote_use_path().exists());
    }

    #[test]
    fn direcciones_del_servidor() {
        let u = ServerUrl::parse("wss://jarvis.ejemplo.es").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (true, "jarvis.ejemplo.es", 443, "/ws")
        );
        assert_eq!(u.http_base(), "https://jarvis.ejemplo.es");
        let u = ServerUrl::parse("ws://192.168.1.5:8765/ws").unwrap();
        assert_eq!(
            (u.tls, u.port, u.http_base()),
            (false, 8765, "http://192.168.1.5:8765".to_string())
        );
        assert_eq!(ServerUrl::parse("http://kio:8770/").unwrap().path, "/ws");
        assert!(ServerUrl::parse("ftp://x").is_none() && ServerUrl::parse("nada").is_none());
    }

    #[test]
    fn el_hello_del_nodo() {
        let cfg = crate::config::parse("");
        let h = hello("tok", "pc", &cfg);
        assert_eq!(
            (
                h["role"].as_str(),
                h["protocol"].as_u64(),
                h["node"].as_str()
            ),
            (Some("node"), Some(2), Some("pc"))
        );
        assert!(
            h["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "ask")
        );
        assert!(
            h.get("local_model").is_none(),
            "sin modelo local configurado no se anuncia"
        );
    }
}
