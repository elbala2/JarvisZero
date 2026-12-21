//! Los programas de terminal que hay debajo. Cada uno sabe lanzarse, retomar su conversación, leer
//! lo que escribe y pasar sus permisos por la puerta común ([`crate::gate`]).

pub mod acp_client;
pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod local;
pub mod opencode;

use crate::fallback::Candidate;
use crate::gate::{Ask, Gate};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

/// Lo que va saliendo de un turno.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// Un mensaje completo del modelo.
    Text(String),
    /// Va a usar una herramienta (ya con nombres de Claude cuando se puede: `Bash`, `Write`…).
    Tool {
        name: String,
        input: Value,
    },
    /// El identificador de la conversación en ese programa (para retomarla).
    Session(String),
    Error(String),
    /// Aviso de JarvisZero (no del modelo), p. ej. que se ha cambiado de modelo.
    Notice(String),
}

/// Quien recibe el turno: lo muestra y responde a las confirmaciones.
pub trait Sink: Send + Sync {
    fn emit(&self, out: Out);
    /// Pregunta al usuario. Si no contesta a tiempo, `false`.
    fn ask(&self, ask: &Ask) -> bool;
    /// Herramientas de un dispositivo conectado (el móvil, por el gateway), en forma de MCP
    /// (`name`, `description`, `inputSchema`). Las ofrece el puente como `movil__<nombre>`.
    fn device_tools(&self) -> Vec<Value> {
        Vec::new()
    }
    /// Ejecuta una herramienta del dispositivo y devuelve su resultado (un objeto JSON).
    fn device_call(&self, _name: &str, _arguments: &Value) -> Value {
        serde_json::json!({"error": "sin_dispositivo", "detail": "no hay ningún móvil conectado"})
    }
    /// La etapa en curso de una tarea encargada a un equipo («Compilando…»). Llega con la señal de
    /// actividad (cada ~5 s); quien no la muestre la ignora.
    fn stage(&self, _task: &str, _stage: &str) {}
    /// Una tarea encargada ha terminado y ninguna llamada del modelo esperaba su resultado: se avisa
    /// a quien la encargó. `true` si le ha llegado.
    fn task_done(&self, _task: &str, _status: &Value) -> bool {
        false
    }
    /// Un programa no ha podido responder porque le falta la sesión (o ha caducado). `engine` es el
    /// proveedor («claude», «codex-api»…). Se avisa aunque otro modelo acabe respondiendo.
    fn auth_required(&self, _engine: &str, _name: &str, _message: &str) {}
    /// Lo que ha devuelto un conector (resumido por el puente), para que el cliente lo muestre:
    /// `connector`, `title`, `tool`, `toolTitle`, `arguments`, `text` y, si lo hay, `data`.
    fn connector_result(&self, _result: &Value) {}
}

pub struct Turn<'a> {
    pub candidate: &'a Candidate,
    pub workspace: &'a Path,
    pub prompt: &'a str,
    /// Instrucciones de sistema (se mandan al abrir la conversación, no al retomarla).
    pub system: &'a str,
    pub resume: Option<&'a str>,
    /// `false` para los resúmenes: sin herramientas.
    pub tools: bool,
    pub gate: Arc<Gate>,
    pub sink: &'a dyn Sink,
    /// El proceso en marcha, para poder cancelarlo.
    pub pid: &'a AtomicI32,
    /// La configuración del modelo local (para el programa «local»).
    pub local: &'a crate::config::LocalConfig,
}

pub fn run(turn: &Turn) -> std::io::Result<()> {
    match turn.candidate.program() {
        "claude" => claude::run(turn),
        "codex" => codex::run(turn),
        "antigravity" => antigravity::run(turn),
        "opencode" => opencode::run(turn),
        "local" => local::run(turn),
        other => Err(std::io::Error::other(format!(
            "programa desconocido: {other}"
        ))),
    }
}

/// Instrucciones de sistema más la nota de permisos (para los que no tienen mensaje de sistema aparte,
/// va delante de la primera orden).
pub fn first_message(turn: &Turn, note: &str) -> String {
    if turn.resume.is_some() {
        return turn.prompt.to_string();
    }
    let head = [turn.system.trim(), note.trim()]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    if head.is_empty() {
        turn.prompt.to_string()
    } else {
        format!("{head}\n\n{}", turn.prompt)
    }
}

/// Nota común: el espacio de trabajo y cómo funcionan los permisos.
pub fn permissions_note(workspace: &Path) -> String {
    format!(
        "Permisos: los media JarvisZero. Tu espacio de trabajo es {}: ahí puedes trabajar libremente. \
Las acciones arriesgadas y los cambios fuera de él le piden confirmación al usuario solas: simplemente \
inténtalas, sin pedir permiso tú antes, y da a cada orden de shell una descripción corta en lenguaje llano \
que empiece por un verbo en infinitivo, porque se le lee como «Necesito permiso para …». Si te deniegan \
una acción, acéptalo y dilo brevemente.",
        workspace.display()
    )
}

/// Claves de API: con «-api» se pasa la del entorno o la del llavero (`secret-tool`, servicio
/// `jarvis`, el mismo que usa la ventana de ajustes de Jarvis); sin él se quitan, para que use la
/// cuenta con la que se inició sesión.
pub fn apply_keys(command: &mut Command, candidate: &Candidate) -> std::io::Result<()> {
    let variable = match candidate.program() {
        "claude" => "ANTHROPIC_API_KEY",
        "codex" => "CODEX_API_KEY",
        "antigravity" => "GEMINI_API_KEY",
        _ => return Ok(()),
    };
    if !candidate.api() {
        command.env_remove(variable);
        return Ok(());
    }
    if std::env::var(variable).is_ok_and(|v| !v.is_empty()) {
        return Ok(());
    }
    let key = Command::new("secret-tool")
        .args(["lookup", "service", "jarvis", "provider", &candidate.engine])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|k| !k.is_empty());
    match key {
        Some(k) => {
            command.env(variable, k);
            Ok(())
        }
        None => Err(std::io::Error::other(format!(
            "falta la clave de API de {} ({variable})",
            candidate.name()
        ))),
    }
}

/// Lanza el programa en el espacio de trabajo y entrega cada línea JSON que escribe. Si acaba mal,
/// lo último de su salida de error llega como `Out::Error`.
pub fn run_json_lines(
    mut command: Command,
    turn: &Turn,
    mut on_event: impl FnMut(&Value),
) -> std::io::Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    die_with_parent(&mut command);
    let mut child = command
        .current_dir(turn.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| std::io::Error::new(e.kind(), format!("{program}: {e}")))?;
    turn.pid.store(child.id() as i32, Ordering::SeqCst);
    let mut err_pipe = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let Ok(line) = line else { break };
        if let Ok(ev) = serde_json::from_str::<Value>(&line) {
            on_event(&ev);
        }
    }
    let status = child.wait()?;
    turn.pid.store(0, Ordering::SeqCst);
    let err = err_thread.join().unwrap_or_default();
    if !status.success()
        && status.signal() != Some(15)
        && status.signal() != Some(9)
        && !err.trim().is_empty()
    {
        turn.sink.emit(Out::Error(tail(err.trim(), 300)));
    }
    Ok(())
}

pub fn tail(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

/// El programa muere si muere JarvisZero (si no, un Claude o un Codex se quedarían trabajando solos).
pub fn die_with_parent(command: &mut Command) {
    // SAFETY: prctl es seguro entre fork y exec.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

/// Termina el proceso de un turno (y los que haya lanzado él).
pub fn terminate(pid: i32) {
    if pid > 0 {
        // SAFETY: señal a un grupo de procesos propio.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
            libc::kill(pid, libc::SIGTERM);
        }
    }
}
