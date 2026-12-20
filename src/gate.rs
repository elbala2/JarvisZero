//! La puerta de permisos: aplica la política y, si toca preguntar, se lo pide al cliente (Jarvis,
//! un editor por ACP o la terminal).
//!
//! Los programas que solo admiten hooks de proceso (Claude Code, Antigravity) llaman a
//! `jarvis-zero hook --gate <socket>`; ese proceso pregunta a la puerta por un socket Unix que solo
//! existe mientras dura el turno. Cualquier fallo (sin socket, sin respuesta, plazo agotado) es «no».

use crate::engine::Sink;
use crate::policy::{self, Call, Decision, Scope};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Cuánto vale una aprobación para lo arriesgado pero no brusco.
const APPROVAL_WINDOW: Duration = Duration::from_secs(600);

/// Segundos que el programa deja al hook. Siempre más de lo que espera el hook ([`hook_command`]) y este
/// más que la confirmación: si el programa lo cortara antes, podría seguir sin permiso.
pub fn hook_timeout() -> u64 {
    crate::config::load().confirm_seconds + 20
}

/// Lo que se pregunta al usuario.
#[derive(Clone, Debug)]
pub struct Ask {
    pub question: String,
    pub detail: String,
    pub call: Call,
}

pub struct Gate {
    pub scope: Scope,
    sink: Arc<dyn Sink>,
    approved_at: Mutex<Option<Instant>>,
    /// Para resúmenes: ninguna herramienta.
    deny_all: bool,
    /// El arnés del agente (reglas y perfil encima de la política común).
    harness: crate::harness::Harness,
}

impl Gate {
    pub fn new(workspace: &Path, sink: Arc<dyn Sink>, deny_all: bool) -> Gate {
        Gate {
            scope: Scope::new(workspace),
            sink,
            approved_at: Mutex::new(None),
            deny_all,
            harness: crate::harness::Harness::default(),
        }
    }

    pub fn with_harness(mut self, harness: crate::harness::Harness) -> Gate {
        self.harness = harness;
        self
    }

    /// ¿Se permite? Con el motivo, que algunos programas le pasan al modelo.
    pub fn decide(&self, call: &Call) -> (bool, String) {
        if self.deny_all {
            return (false, "Ahora no se pueden usar herramientas.".into());
        }
        let recent = self
            .approved_at
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < APPROVAL_WINDOW);
        let base = policy::classify(call, &self.scope, recent);
        match self.harness.adjust(call, &self.scope, base) {
            Decision::Allow => (true, String::new()),
            Decision::Deny(why) => (false, why),
            Decision::Ask {
                question, detail, ..
            } => {
                let ok = self.sink.ask(&Ask {
                    question,
                    detail,
                    call: call.clone(),
                });
                if ok {
                    *self.approved_at.lock().unwrap() = Some(Instant::now());
                    (true, "El usuario lo ha permitido.".into())
                } else {
                    (
                        false,
                        "El usuario NO lo ha permitido. No lo intentes de otra forma.".into(),
                    )
                }
            }
        }
    }
}

impl Gate {
    /// Herramientas del dispositivo conectado (ninguna en los resúmenes).
    pub fn device_tools(&self) -> Vec<Value> {
        if self.deny_all {
            Vec::new()
        } else {
            self.sink.device_tools()
        }
    }

    pub fn has_device(&self) -> bool {
        !self.device_tools().is_empty()
    }

    /// Las herramientas del móvil no pasan por la política: el propio móvil pide confirmación en
    /// pantalla antes de cualquier acción con efecto fuera (correo, SMS, llamada, web).
    /// Un resultado de conector para el cliente (solo se muestra; no cambia nada).
    pub fn connector_result(&self, result: &Value) {
        if !self.deny_all {
            self.sink.connector_result(result)
        }
    }

    pub fn device_call(&self, name: &str, arguments: &Value) -> Value {
        if self.deny_all {
            return json!({"error": "sin_herramientas", "detail": "Ahora no se pueden usar herramientas."});
        }
        self.sink.device_call(name, arguments)
    }
}

/// El socket de la puerta durante un turno. Al soltarlo se cierra y se borra.
pub struct HookServer {
    pub path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl HookServer {
    pub fn start(gate: Arc<Gate>) -> std::io::Result<HookServer> {
        static N: AtomicU64 = AtomicU64::new(0);
        let path = crate::config::runtime_dir().join(format!(
            "jarvis-zero-{}-{}.sock",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        // Solo el usuario puede hablar con la puerta.
        let _ =
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let gate = gate.clone();
                std::thread::spawn(move || serve(conn, &gate));
            }
        });
        Ok(HookServer { path, stop })
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path); // despierta al hilo para que vea la orden de parar
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve(conn: UnixStream, gate: &Gate) {
    let mut line = String::new();
    let mut reader = BufReader::new(&conn);
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let msg: Value = serde_json::from_str(&line).unwrap_or_default();
    let mut conn = &conn;
    // El puente pregunta también por las herramientas del móvil y las ejecuta por aquí.
    match msg["format"].as_str() {
        Some("device_tools") => {
            let _ = writeln!(conn, "{}", json!({"tools": gate.device_tools()}));
            return;
        }
        Some("result") => {
            gate.connector_result(&msg["hook"]);
            let _ = writeln!(conn, "{{}}");
            return;
        }
        Some("device") => {
            let result = gate.device_call(
                msg["hook"]["name"].as_str().unwrap_or(""),
                &msg["hook"]["arguments"],
            );
            let _ = writeln!(conn, "{}", json!({"result": result}));
            return;
        }
        _ => {}
    }
    let call = match msg["format"].as_str() {
        Some("agy") => policy::from_antigravity_hook(&msg["hook"]),
        Some("mcp") => policy::from_connector(&msg["hook"]),
        _ => policy::from_claude_hook(&msg["hook"]),
    };
    let (allow, reason) = gate.decide(&call);
    let _ = writeln!(conn, "{}", json!({"allow": allow, "reason": reason}));
}

/// `jarvis-zero hook --gate <socket> [--format claude|agy]`: lo que ejecutan los programas antes de
/// cada herramienta. Lee su entrada, pregunta a la puerta y contesta en el formato del programa.
pub fn hook_command(args: &[String]) -> i32 {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let format = value("--format").unwrap_or_else(|| "claude".into());
    let mut input = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
    let hook: Value = serde_json::from_str(&input).unwrap_or_default();
    let ask = || -> std::io::Result<(bool, String)> {
        let path = value("--gate").ok_or_else(|| std::io::Error::other("falta --gate"))?;
        let mut s = UnixStream::connect(path)?;
        // El programa espera al hook algo más ([`hook_timeout`]); la confirmación se cierra antes.
        s.set_read_timeout(Some(Duration::from_secs(
            crate::config::load().confirm_seconds + 10,
        )))?;
        writeln!(s, "{}", json!({"format": format, "hook": hook}))?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line)?;
        let r: Value = serde_json::from_str(&line).map_err(std::io::Error::other)?;
        Ok((
            r["allow"] == true,
            r["reason"].as_str().unwrap_or("").to_string(),
        ))
    };
    let (allow, reason) =
        ask().unwrap_or_else(|e| (false, format!("No se pudo consultar a JarvisZero: {e}")));
    let out = if format == "agy" {
        // Antigravity solo frena con `deny`: `allow`/`ask` acaban ejecutándose. Solo dos respuestas.
        json!({"decision": if allow { "auto_approve" } else { "deny" }, "reason": reason})
    } else {
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
            "permissionDecision": if allow { "allow" } else { "deny" }, "permissionDecisionReason": reason}})
    };
    println!("{out}");
    0
}
