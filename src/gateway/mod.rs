//! `jarvis-zero gateway`: el cerebro y los conectores de JarvisZero para la app del móvil.
//!
//! Un solo puerto (por defecto `0.0.0.0:8765`, solo red local) con:
//! - `GET /ws`: WebSocket con el protocolo v1 de JarvisMobile ([`session`]; CONTRACT.md §6, y las
//!   extensiones documentadas en el README: permisos, sesión y lista de modelos).
//! - `POST /v1/chat/completions` y `GET /v1/models`: API compatible con OpenAI, con SSE ([`openai`]).
//! - `GET /health`: sin autenticación, solo dice que está vivo.
//!
//! Autenticación con un token compartido que se genera la primera vez y se guarda en
//! `~/.config/jarvis-zero/gateway-token` (permisos 0600; nunca en el repositorio). Por WebSocket va en el
//! primer mensaje (`hello`); si no vale, se cierra con 4401. Por HTTP, `Authorization: Bearer <token>`.
//!
//! Las acciones peligrosas que pida el modelo pasan por la misma puerta y política que el resto
//! ([`crate::gate`]); si hay que preguntar, se pregunta al móvil (`permission_request`).

pub mod browser;
pub mod clients;
pub mod device;
#[cfg(test)]
mod e2e;
pub mod nodes;
pub mod openai;
pub mod session;
pub mod ws;

use crate::agent::Agent;
use crate::config::Config;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Cuánto se espera al resultado de una herramienta del móvil (el usuario puede tener que confirmar).
pub const DEVICE_TIMEOUT_SECONDS: u64 = 100;
/// Espacio de nombres de las herramientas que ofrece el Jarvis de escritorio por su propia conexión.
pub const DESKTOP_NS: &str = "pc";
/// La versión del protocolo (la 2 añade nodos y el respaldo con el modelo local del dispositivo; se
/// sigue aceptando la 1).
pub const PROTOCOL: u64 = 2;
const MAX_CONNECTIONS: usize = 16;
const MAX_HEADERS: usize = 16 * 1024;

pub struct Server {
    pub agent: Agent,
    pub token: String,
    pub workspace: PathBuf,
    /// Equipos del usuario conectados como nodos (protocolo v2).
    pub nodes: Arc<nodes::Nodes>,
    /// Los clientes conectados (para preguntar en el dispositivo que usa el usuario).
    pub clients: Arc<clients::Clients>,
}

impl Server {
    pub fn new(cfg: Config, token: String) -> Server {
        let workspace = Some(PathBuf::from(crate::config::expand_home(
            &cfg.gateway.workspace,
        )))
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(crate::config::home);
        Server {
            agent: Agent { cfg },
            token,
            workspace,
            nodes: Arc::default(),
            clients: Arc::default(),
        }
    }

    pub fn authorized(&self, token: &str) -> bool {
        constant_time_eq(token.trim().as_bytes(), self.token.as_bytes())
    }

    /// La lista de modelos para el móvil (la suya del gateway o la general).
    pub fn models(&self) -> Vec<String> {
        let g = &self.agent.cfg.gateway.models;
        if g.is_empty() {
            self.agent.cfg.models.clone()
        } else {
            g.clone()
        }
    }

    /// El primer modelo disponible de una lista (lo que se anuncia como `brain`).
    pub fn brain(&self, models: &[String]) -> String {
        let chain =
            crate::local::with_fallback(crate::fallback::chain(models), &self.agent.cfg.local);
        crate::fallback::available(chain)
            .first()
            .map(|c| c.key())
            .unwrap_or_default()
    }

    /// Instrucciones de sistema para las conversaciones del móvil.
    pub fn system_prompt(&self, device: &str) -> String {
        self.system_prompt_for(device, false)
    }

    /// Como [`Self::system_prompt`], pero `desktop` = le habla el Jarvis del ordenador (`hello.client = "desktop"`):
    /// no hay herramientas del móvil y lo del PC lo hace él mismo (`pc__ask`).
    pub fn system_prompt_for(&self, device: &str, desktop: bool) -> String {
        self.system_prompt_for_client(device, if desktop { "desktop" } else { "mobile" })
    }

    /// Como [`Self::system_prompt_for`], según el cliente: `desktop`, `browser` (el navegador FlameBird) o el móvil.
    pub fn system_prompt_for_client(&self, device: &str, client: &str) -> String {
        let desktop = client == "desktop";
        let note = if client == "browser" {
            browser::system_note(device)
        } else if desktop {
            format!(
                "El usuario te habla desde el Jarvis de su ordenador ({device}), a menudo por voz: responde en español de \
España, breve y natural; tu respuesta se lee en voz alta y se ve en un chat con markdown. Lo que haya que hacer EN su \
ordenador (abrir apps o webs, ventanas, archivos, volumen, música, capturas, notificaciones, presentaciones en la \
pizarra…) encárgaselo entero con la herramienta «pc__ask», que conoce ese ordenador y sus costumbres; si no tienes esa \
herramienta, di claramente que ahora no puedes actuar en su ordenador. Si faltan datos imprescindibles, pregunta; no inventes."
            )
        } else {
            format!(
                "El usuario te habla desde su móvil ({device}), a menudo por voz: responde en español de España, breve y \
natural, sin tablas ni formato complicado. Para cosas del teléfono (su calendario, recordatorios, correo, llamadas, \
SMS, alarmas, abrir webs, la hora local) usa las herramientas del móvil: se llaman «movil__<herramienta>» dentro del servidor \
«conectores». Para una alarma sin destino explícito, incluso «pon una alarma a las 09:00», selecciona siempre \
«movil__alarm_set»: es la alarma local Android, no un trabajo «pc__…» ni un pc job. Si «movil__alarm_set» no aparece, \
devuelve un fallo claro y no la redirijas al PC. Solo usa un destino «pc__…» cuando el usuario lo haya pedido explícitamente. \
Para saber la fecha y hora del usuario usa «movil__current_time». Si faltan datos imprescindibles, pregunta; no inventes."
            )
        };
        let cfg = &self.agent.cfg;
        [
            cfg.system_prompt.trim(),
            &note,
            cfg.gateway.system_prompt.trim(),
        ]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n")
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Direcciones de la red local: privadas, de enlace local, la propia máquina y Tailscale (100.64/10).
pub fn is_local_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local_network(IpAddr::V4(v4)),
            None => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        },
    }
}

pub fn token_path() -> PathBuf {
    crate::config::config_path().with_file_name("gateway-token")
}

/// El token compartido: lo lee o, si no hay (o `rotate`), crea uno nuevo solo legible por el usuario.
pub fn token(rotate: bool) -> std::io::Result<String> {
    let path = token_path();
    if !rotate && let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() >= 16 {
            return Ok(t);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let token = crate::connectors::oauth::random(32);
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new();
    f.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o600);
    f.open(&tmp)?.write_all(format!("{token}\n").as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(token)
}

/// La IP de este equipo en la red local (sin mandar nada: solo elige la ruta).
pub fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// Una petición HTTP/1.1 (cabeceras con el nombre en minúsculas).
#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Lo que va tras «?» en la dirección (sin decodificar).
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn bearer(&self) -> Option<&str> {
        let v = self.header("authorization")?;
        v.strip_prefix("Bearer ").or(v.strip_prefix("bearer "))
    }

    fn is_websocket(&self) -> bool {
        self.header("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    }
}

pub fn read_request(r: &mut impl BufRead) -> std::io::Result<Request> {
    let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(bad("petición no válida"));
    };
    let mut req = Request {
        method: method.to_string(),
        path: target.split('?').next().unwrap_or("").to_string(),
        query: target.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default(),
        ..Default::default()
    };
    let mut total = line.len();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Err(bad("cabeceras incompletas"));
        }
        total += line.len();
        if total > MAX_HEADERS {
            return Err(bad("cabeceras demasiado grandes"));
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            req.headers
                .push((k.trim().to_lowercase(), v.trim().to_string()));
        }
    }
    let length: usize = req
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if length > ws::MAX_MESSAGE {
        return Err(bad("cuerpo demasiado grande"));
    }
    req.body = vec![0; length];
    r.read_exact(&mut req.body)?;
    Ok(req)
}

pub fn respond(mut w: &TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let body = body.to_string();
    let _ = write!(
        w,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = w.flush();
}

/// Error con la forma de la API de OpenAI.
pub fn api_error(message: &str, kind: &str) -> Value {
    json!({"error": {"message": message, "type": kind}})
}

fn handle(stream: TcpStream, server: &Server) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let Ok(req) = read_request(&mut reader) else {
        respond(
            &stream,
            400,
            &api_error("petición no válida", "invalid_request_error"),
        );
        return;
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => respond(
            &stream,
            200,
            &json!({"ok": true, "protocol": PROTOCOL, "protocols": [1, 2]}),
        ),
        ("GET", "/ws" | "/") if req.is_websocket() => {
            let Some(key) = req.header("sec-websocket-key") else {
                respond(
                    &stream,
                    400,
                    &api_error("falta Sec-WebSocket-Key", "invalid_request_error"),
                );
                return;
            };
            let mut w = &stream;
            let ok = write!(w, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", ws::accept_key(key))
                .and_then(|_| w.flush());
            if ok.is_ok() {
                session::run(stream, reader, server);
            }
        }
        (_, "/v1/chat/completions" | "/v1/models" | "/chat/completions" | "/models") => {
            if !req.bearer().is_some_and(|t| server.authorized(t)) {
                respond(
                    &stream,
                    401,
                    &api_error("token no válido", "invalid_api_key"),
                );
                return;
            }
            let _ = stream.set_read_timeout(None);
            match (req.method.as_str(), req.path.ends_with("/models")) {
                ("GET", true) => respond(&stream, 200, &openai::models(server)),
                ("POST", false) => openai::chat(&stream, &req, server),
                _ => respond(
                    &stream,
                    404,
                    &api_error("no existe", "invalid_request_error"),
                ),
            }
        }
        _ => respond(
            &stream,
            404,
            &api_error("no existe", "invalid_request_error"),
        ),
    }
}

/// Acepta conexiones para siempre (cada una en su hilo).
pub fn accept_loop(listener: TcpListener, server: Arc<Server>) {
    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let Ok(peer) = stream.peer_addr() else {
            continue;
        };
        if !server.agent.cfg.gateway.allow_public && !is_local_network(peer.ip()) {
            eprintln!("jarvis-zero gateway: rechazada {peer} (fuera de la red local)");
            respond(
                &stream,
                403,
                &api_error("solo se aceptan conexiones de la red local", "forbidden"),
            );
            continue;
        }
        if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            respond(
                &stream,
                503,
                &api_error("demasiadas conexiones", "overloaded"),
            );
            continue;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (server, active) = (server.clone(), active.clone());
        std::thread::spawn(move || {
            handle(stream, &server);
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn urls(listen: &str) -> Vec<String> {
    let port = listen.rsplit(':').next().unwrap_or("8765");
    let host = listen
        .rsplit_once(':')
        .map(|(h, _)| h.trim_matches(['[', ']']))
        .unwrap_or("");
    let ip = match host {
        "0.0.0.0" | "::" | "" => lan_ip()
            .map(|i| i.to_string())
            .unwrap_or_else(|| "IP-DEL-PC".into()),
        h => h.to_string(),
    };
    vec![
        format!("ws://{ip}:{port}/ws"),
        format!("http://{ip}:{port}/v1"),
    ]
}

const HELP: &str = "Uso: jarvis-zero gateway [--listen dirección:puerto]
       jarvis-zero gateway token [--rotate]   El token para la app (y las direcciones); --rotate crea otro
Configuración en [gateway] de config.toml. El token está en ~/.config/jarvis-zero/gateway-token.";

/// `jarvis-zero gateway …`.
pub fn command(args: &[String]) -> i32 {
    let mut cfg = crate::config::load();
    if let Some(l) = args
        .iter()
        .position(|a| a == "--listen")
        .and_then(|i| args.get(i + 1))
    {
        cfg.gateway.listen = l.clone();
    }
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            0
        }
        Some("token") => match token(args.iter().any(|a| a == "--rotate")) {
            Ok(t) => {
                println!("Token: {t}");
                for u in urls(&cfg.gateway.listen) {
                    println!("       {u}");
                }
                0
            }
            Err(e) => {
                eprintln!(
                    "jarvis-zero: no se pudo crear el token ({}): {e}",
                    token_path().display()
                );
                1
            }
        },
        None | Some("--listen") => {
            let t = match token(false) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!(
                        "jarvis-zero: no se pudo crear el token ({}): {e}",
                        token_path().display()
                    );
                    return 1;
                }
            };
            let listener = match TcpListener::bind(&cfg.gateway.listen) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!(
                        "jarvis-zero: no se pudo escuchar en {}: {e}",
                        cfg.gateway.listen
                    );
                    return 1;
                }
            };
            eprintln!(
                "jarvis-zero gateway: escuchando en {}{}",
                cfg.gateway.listen,
                if cfg.gateway.allow_public {
                    ""
                } else {
                    " (solo red local)"
                }
            );
            for u in urls(&cfg.gateway.listen) {
                eprintln!("  {u}");
            }
            eprintln!(
                "  token: jarvis-zero gateway token  ({})",
                token_path().display()
            );
            accept_loop(listener, Arc::new(Server::new(cfg, t)));
            0
        }
        Some(other) => {
            eprintln!("jarvis-zero gateway: orden desconocida «{other}»\n\n{HELP}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alarma_a_las_nueve_es_local_y_el_pc_requiere_destino_explicito() {
        // La ruta implícita es móvil; la ruta al PC solo queda permitida con destino explícito.
        let server = Server::new(Config::default(), "test".into());
        let note = server.system_prompt_for("Pixel", false);
        assert!(note.contains("«movil__alarm_set»"));
        assert!(note.contains("09:00"));
        assert!(note.contains("no un trabajo «pc__…» ni un pc job"));
        assert!(note.contains(
            "Solo usa un destino «pc__…» cuando el usuario lo haya pedido explícitamente"
        ));
    }

    #[test]
    fn solo_red_local() {
        for ip in [
            "127.0.0.1",
            "192.168.1.20",
            "10.0.0.5",
            "172.20.1.1",
            "100.101.102.103",
            "169.254.1.1",
            "::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local_network(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "100.128.0.1",
            "172.32.0.1",
            "2001:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_local_network(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn el_token_se_compara_entero() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abd", b"abc"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"", b""), "un token vacío nunca vale");
    }

    #[test]
    fn lee_la_peticion() {
        let raw = b"POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer tok\r\nContent-Length: 2\r\n\r\n{}resto";
        let req = read_request(&mut &raw[..]).unwrap();
        assert_eq!(
            (req.method.as_str(), req.path.as_str()),
            ("POST", "/v1/chat/completions")
        );
        assert_eq!(req.bearer(), Some("tok"));
        assert_eq!(req.body, b"{}");
        assert!(read_request(&mut &b"basura"[..]).is_err());
    }
}
