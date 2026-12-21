//! Cliente WebSocket saliente (`wss://` con TLS o `ws://`) para hablar con un gateway de JarvisZero o con
//! JarvisAgents, y utilidades que comparten los clientes: la etapa de una herramienta en palabras del
//! usuario, archivos privados y contraseñas sin eco.

use crate::gateway::ws;
use serde_json::Value;
use std::io::{self, BufRead, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
