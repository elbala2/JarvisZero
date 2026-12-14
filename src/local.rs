//! Modelo local bajo demanda (el modelo «local» de la lista).
//!
//! Un modelo pequeño que corre en este ordenador, para tareas simples y como respaldo cuando los
//! remotos fallan o se agotan. No está siempre cargado: se arranca al llegarle una petición y se
//! descarga tras `[local] idle_minutes` sin uso, para no ocupar la GPU.
//!
//! - **llama-server** (llama.cpp): un vigilante aparte (`jarvis-zero local supervise`, sin terminal y
//!   que sobrevive a quien lo lanzó) arranca `llama-server` en `127.0.0.1:<port>` y lo para cuando
//!   lleva ese tiempo sin peticiones. La última petición se apunta en
//!   `$XDG_RUNTIME_DIR/jarvis-zero-local.last`; un cerrojo (`flock`) impide que haya dos vigilantes.
//! - **Ollama**: el modelo se descarga solo con `keep_alive`; si el servicio de Ollama no está en
//!   marcha y está instalado, el vigilante arranca `ollama serve` y lo para igual.
//! - **openai**: cualquier servidor compatible que ya esté en marcha (no se gestiona).

use crate::config::LocalConfig;
use serde_json::{Value, json};
use std::io::{Read, Seek, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const OLLAMA_URL: &str = "http://127.0.0.1:11434";

#[derive(Clone, Debug, PartialEq)]
pub enum Backend {
    /// llama.cpp: el programa y el archivo GGUF.
    LlamaServer { binary: PathBuf, model: String },
    /// Ollama: el programa (si está instalado, para poder arrancarlo) y su URL.
    Ollama {
        binary: Option<PathBuf>,
        url: String,
    },
    /// Un servidor compatible con OpenAI que ya está en marcha (URL base con `/v1`).
    OpenAi { url: String },
}

fn installed(cfg: &LocalConfig, program: &str) -> Option<PathBuf> {
    let custom = PathBuf::from(&cfg.command);
    if !cfg.command.is_empty()
        && custom
            .file_name()
            .is_some_and(|n| n.to_string_lossy().contains(program))
    {
        return custom.is_file().then_some(custom);
    }
    let p = crate::config::which(program);
    p.is_file().then_some(p)
}

/// Qué servidor usar con esta configuración, o por qué no hay ninguno.
pub fn resolve(cfg: &LocalConfig) -> Result<Backend, String> {
    let gguf = cfg.model.to_lowercase().ends_with(".gguf");
    let llama = || -> Result<Backend, String> {
        if !gguf {
            return Err(
                "para llama-server, `[local] model` tiene que ser la ruta de un archivo .gguf"
                    .into(),
            );
        }
        if !Path::new(&cfg.model).is_file() {
            return Err(format!("no existe el modelo {}", cfg.model));
        }
        let binary = installed(cfg, "llama-server").ok_or("llama-server no está instalado")?;
        Ok(Backend::LlamaServer {
            binary,
            model: cfg.model.clone(),
        })
    };
    let ollama = || -> Result<Backend, String> {
        if cfg.model.is_empty() || gguf {
            return Err("para Ollama, `[local] model` tiene que ser el nombre de un modelo (p. ej. «qwen2.5:3b»)".into());
        }
        let binary = installed(cfg, "ollama");
        if binary.is_none() && cfg.url.is_empty() {
            return Err("Ollama no está instalado".into());
        }
        Ok(Backend::Ollama {
            binary,
            url: if cfg.url.is_empty() {
                OLLAMA_URL.into()
            } else {
                cfg.url.clone()
            },
        })
    };
    match cfg.backend.as_str() {
        "llama-server" | "llama.cpp" | "llamacpp" => llama(),
        "ollama" => ollama(),
        "openai" if cfg.url.is_empty() => {
            Err("para «openai», `[local] url` tiene que ser la URL base del servidor".into())
        }
        "openai" => Ok(Backend::OpenAi {
            url: cfg.url.clone(),
        }),
        _ if cfg.model.is_empty() => {
            Err("no hay modelo local configurado (`[local] model` en config.toml)".into())
        }
        _ if gguf => llama(),
        _ => ollama(),
    }
}

/// Si hay un modelo local utilizable (sin arrancar nada).
pub fn configured(cfg: &LocalConfig) -> bool {
    resolve(cfg).is_ok()
}

/// La lista con «local» al final como respaldo (si `[local] fallback` y hay modelo local utilizable).
pub fn with_fallback(
    mut chain: Vec<crate::fallback::Candidate>,
    cfg: &LocalConfig,
) -> Vec<crate::fallback::Candidate> {
    if cfg.fallback
        && !chain.is_empty()
        && !chain.iter().any(|c| c.program() == "local")
        && configured(cfg)
    {
        chain.extend(crate::fallback::Candidate::parse("local"));
    }
    chain
}

fn last_path() -> PathBuf {
    crate::config::runtime_dir().join("jarvis-zero-local.last")
}

fn lock_path() -> PathBuf {
    crate::config::runtime_dir().join("jarvis-zero-local.lock")
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Apunta que se acaba de usar (el vigilante cuenta la inactividad desde aquí).
pub fn touch() {
    let _ = std::fs::write(last_path(), format!("{}", now()));
}

/// Segundos desde la última petición (mucho si no hay ninguna apuntada).
pub fn idle_seconds() -> f64 {
    std::fs::read_to_string(last_path())
        .ok()
        .and_then(|t| t.trim().parse::<f64>().ok())
        .map(|t| (now() - t).max(0.0))
        .unwrap_or(f64::MAX)
}

/// ¿Toca descargarlo? (separado para poder probarlo).
pub fn should_unload(idle_seconds: f64, idle_minutes: f64) -> bool {
    idle_seconds > idle_minutes * 60.0
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(timeout)
        .build()
}

fn base_url(cfg: &LocalConfig, backend: &Backend) -> String {
    match backend {
        Backend::LlamaServer { .. } => format!("http://127.0.0.1:{}", cfg.port),
        Backend::Ollama { url, .. } | Backend::OpenAi { url } => url.clone(),
    }
}

/// ¿Responde ya (con el modelo cargado, en llama-server)?
pub fn healthy(cfg: &LocalConfig, backend: &Backend) -> bool {
    let base = base_url(cfg, backend);
    let url = match backend {
        Backend::LlamaServer { .. } => format!("{base}/health"),
        Backend::Ollama { .. } => format!("{base}/api/version"),
        Backend::OpenAi { .. } => format!("{base}/models"),
    };
    agent(Duration::from_secs(3)).get(&url).call().is_ok()
}

/// Arranca el vigilante (que arranca el servidor) sin atarlo a este proceso.
fn spawn_supervisor() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log_dir = crate::config::state_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("local.log"))
        .map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command
        .args(["local", "supervise"])
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    // SAFETY: setsid es seguro entre fork y exec. Sesión propia: no muere con la terminal ni con el turno.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("no se pudo arrancar el vigilante del modelo local: {e}"))
}

/// Deja el servidor listo: si no responde, lo arranca y espera a que cargue el modelo.
pub fn ensure_running(cfg: &LocalConfig, backend: &Backend) -> Result<(), String> {
    touch();
    if healthy(cfg, backend) {
        return Ok(());
    }
    match backend {
        Backend::OpenAi { url } => return Err(format!("el servidor local {url} no responde")),
        Backend::Ollama { binary: None, url } => {
            return Err(format!("Ollama no responde en {url}"));
        }
        _ => spawn_supervisor()?,
    }
    let deadline = Instant::now() + Duration::from_secs(cfg.start_seconds);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        if healthy(cfg, backend) {
            return Ok(());
        }
    }
    Err(format!(
        "el modelo local no ha arrancado en {} s (mira {})",
        cfg.start_seconds,
        crate::config::state_dir().join("local.log").display()
    ))
}

/// El cuerpo de la petición, según el servidor.
pub fn request_body(
    backend: &Backend,
    model: &str,
    messages: &[Value],
    idle_minutes: f64,
) -> Value {
    match backend {
        Backend::Ollama { .. } => json!({"model": model, "messages": messages, "stream": false,
            "keep_alive": format!("{}s", (idle_minutes * 60.0).round() as u64)}),
        _ => {
            json!({"model": if model.is_empty() { "local" } else { model }, "messages": messages, "stream": false})
        }
    }
}

/// El texto de la respuesta, según el servidor.
pub fn response_text(backend: &Backend, body: &Value) -> Option<String> {
    let text = match backend {
        Backend::Ollama { .. } => body["message"]["content"].as_str(),
        _ => body["choices"][0]["message"]["content"].as_str(),
    }?;
    Some(strip_thinking(text))
}

/// Algunos modelos pequeños (Qwen 3, DeepSeek R1) piensan en voz alta entre `<think>…</think>`.
pub fn strip_thinking(text: &str) -> String {
    match (text.find("<think>"), text.find("</think>")) {
        (Some(a), Some(b)) if a < b => format!("{}{}", &text[..a], &text[b + "</think>".len()..])
            .trim()
            .to_string(),
        _ => text.trim().to_string(),
    }
}

/// Una respuesta del modelo local. `model` vacío = el de la configuración.
pub fn chat(cfg: &LocalConfig, model: &str, messages: &[Value]) -> Result<String, String> {
    let backend = resolve(cfg)?;
    ensure_running(cfg, &backend)?;
    let model = if model.is_empty() {
        cfg.model.as_str()
    } else {
        model
    };
    let model = match &backend {
        // llama-server ignora el nombre; se manda solo el del archivo.
        Backend::LlamaServer { .. } => Path::new(model)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        _ => model.to_string(),
    };
    let url = match &backend {
        Backend::LlamaServer { .. } => format!("{}/v1/chat/completions", base_url(cfg, &backend)),
        Backend::Ollama { url, .. } => format!("{url}/api/chat"),
        Backend::OpenAi { url } => format!("{url}/chat/completions"),
    };
    let body = request_body(&backend, &model, messages, cfg.idle_minutes);
    // Mientras dure la respuesta se sigue apuntando el uso, para que no se descargue a mitad.
    let busy = AtomicBool::new(true);
    let result = std::thread::scope(|s| {
        s.spawn(|| {
            let mut ticks = 0;
            while busy.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                ticks += 1;
                if ticks % 120 == 0 {
                    touch();
                }
            }
        });
        let r = agent(Duration::from_secs(600))
            .post(&url)
            .send_json(body)
            .map_err(Box::new);
        busy.store(false, Ordering::SeqCst);
        r
    });
    touch();
    let response = match result.map_err(|e| *e) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            return Err(format!(
                "el modelo local ha contestado con error (status {code}): {}",
                crate::engine::tail(text.trim(), 200)
            ));
        }
        Err(e) => return Err(format!("no se pudo hablar con el modelo local: {e}")),
    };
    let body: Value = response
        .into_json()
        .map_err(|e| format!("respuesta del modelo local no válida: {e}"))?;
    response_text(&backend, &body).ok_or_else(|| "el modelo local no ha devuelto texto".into())
}

/// La orden del servidor que arranca el vigilante.
pub fn server_command(cfg: &LocalConfig, backend: &Backend) -> Option<Command> {
    match backend {
        Backend::LlamaServer { binary, model } => {
            let mut c = Command::new(binary);
            c.args([
                "-m",
                model,
                "--host",
                "127.0.0.1",
                "--port",
                &cfg.port.to_string(),
            ]);
            c.args([
                "-ngl",
                &cfg.gpu_layers.to_string(),
                "-c",
                &cfg.context.to_string(),
            ]);
            c.args(&cfg.extra_args);
            Some(c)
        }
        Backend::Ollama {
            binary: Some(binary),
            url,
        } => {
            let mut c = Command::new(binary);
            c.arg("serve").env(
                "OLLAMA_KEEP_ALIVE",
                format!("{}s", (cfg.idle_minutes * 60.0).round() as u64),
            );
            if let Some(host) = url.strip_prefix("http://") {
                c.env("OLLAMA_HOST", host);
            }
            c.args(&cfg.extra_args);
            Some(c)
        }
        _ => None,
    }
}

/// Cerrojo del vigilante. `None` si ya hay otro. Dentro queda el pid (para `local stop`).
fn take_lock() -> Option<std::fs::File> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path())
        .ok()?;
    // SAFETY: flock sobre un descriptor propio y abierto.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return None;
    }
    let _ = f.set_len(0);
    let _ = f.rewind();
    let _ = write!(f, "{}", std::process::id());
    Some(f)
}

/// Pid del vigilante en marcha, si lo hay.
fn supervisor_pid() -> Option<i32> {
    let mut f = std::fs::File::open(lock_path()).ok()?;
    // SAFETY: flock sobre un descriptor propio y abierto.
    let free = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if free {
        return None;
    }
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

/// `jarvis-zero local supervise`: arranca el servidor y lo para tras el tiempo de inactividad.
fn supervise() -> i32 {
    let Some(_lock) = take_lock() else { return 0 };
    let cfg = crate::config::load().local;
    let backend = match resolve(&cfg) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("jarvis-zero local: {e}");
            return 1;
        }
    };
    let Some(mut command) = server_command(&cfg, &backend) else {
        return 0;
    };
    crate::engine::die_with_parent(&mut command);
    touch();
    let mut child = match command.stdin(Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "jarvis-zero local: no se pudo arrancar {:?}: {e}",
                command.get_program()
            );
            return 1;
        }
    };
    eprintln!(
        "jarvis-zero local: arrancado (pid {}), se descarga tras {} min sin uso",
        child.id(),
        cfg.idle_minutes
    );
    loop {
        std::thread::sleep(Duration::from_secs(5));
        if let Ok(Some(status)) = child.try_wait() {
            eprintln!("jarvis-zero local: el servidor ha terminado ({status})");
            return 0;
        }
        if should_unload(idle_seconds(), cfg.idle_minutes) {
            break;
        }
    }
    eprintln!(
        "jarvis-zero local: sin uso en {} min, se descarga",
        cfg.idle_minutes
    );
    // SAFETY: señal a un proceso hijo propio.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    for _ in 0..40 {
        if let Ok(Some(_)) = child.try_wait() {
            return 0;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = child.kill();
    let _ = child.wait();
    0
}

fn status() -> Value {
    let cfg = crate::config::load().local;
    match resolve(&cfg) {
        Err(e) => json!({"configured": false, "error": e, "idleMinutes": cfg.idle_minutes}),
        Ok(backend) => {
            let kind = match &backend {
                Backend::LlamaServer { .. } => "llama-server",
                Backend::Ollama { .. } => "ollama",
                Backend::OpenAi { .. } => "openai",
            };
            json!({"configured": true, "backend": kind, "model": cfg.model, "url": base_url(&cfg, &backend),
                "running": healthy(&cfg, &backend), "supervisor": supervisor_pid(), "idleMinutes": cfg.idle_minutes,
                "fallback": cfg.fallback})
        }
    }
}

const HELP: &str = "Uso: jarvis-zero local <orden> [--json]
  status        Qué modelo local hay configurado y si está cargado
  start         Lo carga ya (sin esperar a una petición)
  stop          Lo descarga ya
  ask <texto>   Una pregunta suelta al modelo local (para probarlo)";

/// `jarvis-zero local …`.
pub fn command(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let positional: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    let cfg = crate::config::load().local;
    let result: Result<Value, String> = match positional.first().copied() {
        Some("supervise") => return supervise(),
        Some("status") => Ok(status()),
        Some("start") => resolve(&cfg)
            .and_then(|b| ensure_running(&cfg, &b))
            .map(|_| json!({})),
        Some("stop") => {
            if let Some(pid) = supervisor_pid() {
                // SAFETY: señal al vigilante; su servidor muere con él (PDEATHSIG).
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            Ok(json!({}))
        }
        Some("ask") => {
            let text = positional[1..].join(" ");
            chat(&cfg, "", &[json!({"role": "user", "content": text})]).map(|t| json!({"text": t}))
        }
        _ => {
            if !as_json {
                println!("{HELP}");
            }
            Err("orden desconocida".into())
        }
    };
    match (result, as_json) {
        (Ok(mut v), true) => {
            v["ok"] = true.into();
            println!("{v}");
            0
        }
        (Err(e), true) => {
            println!("{}", json!({"ok": false, "error": e}));
            1
        }
        (Ok(v), false) => {
            if let Some(t) = v["text"].as_str() {
                println!("{t}");
            } else if v.get("configured").is_some() {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                println!("Hecho.");
            }
            0
        }
        (Err(e), false) => {
            if e != "orden desconocida" {
                eprintln!("jarvis-zero: {e}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(backend: &str, model: &str) -> LocalConfig {
        LocalConfig {
            backend: backend.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn sin_modelo_no_hay_local() {
        assert!(
            resolve(&cfg("auto", ""))
                .unwrap_err()
                .contains("no hay modelo local")
        );
        assert!(resolve(&cfg("openai", "x")).is_err());
        assert_eq!(
            resolve(&LocalConfig {
                url: "http://h:1/v1".into(),
                ..cfg("openai", "x")
            }),
            Ok(Backend::OpenAi {
                url: "http://h:1/v1".into()
            })
        );
        assert!(
            resolve(&cfg("llama-server", "qwen2.5:3b"))
                .unwrap_err()
                .contains(".gguf")
        );
        assert!(
            resolve(&cfg("llama-server", "/no/existe.gguf"))
                .unwrap_err()
                .contains("no existe")
        );
        // Ollama por URL aunque no esté instalado aquí.
        let o = resolve(&LocalConfig {
            url: "http://127.0.0.1:1".into(),
            ..cfg("auto", "qwen2.5:3b")
        })
        .unwrap();
        assert!(matches!(o, Backend::Ollama { .. }));
    }

    #[test]
    fn cuerpo_y_respuesta_segun_el_servidor() {
        let msgs = [json!({"role": "user", "content": "hola"})];
        let ollama = Backend::Ollama {
            binary: None,
            url: OLLAMA_URL.into(),
        };
        let b = request_body(&ollama, "qwen2.5:3b", &msgs, 5.0);
        assert_eq!(b["keep_alive"], "300s");
        assert_eq!(b["stream"], false);
        assert_eq!(
            response_text(&ollama, &json!({"message": {"content": " hola "}})).unwrap(),
            "hola"
        );
        let oa = Backend::OpenAi { url: "x".into() };
        assert_eq!(request_body(&oa, "", &msgs, 5.0)["model"], "local");
        assert_eq!(
            response_text(
                &oa,
                &json!({"choices": [{"message": {"content": "<think>mmm</think>\nVale."}}]})
            )
            .unwrap(),
            "Vale."
        );
        assert!(response_text(&oa, &json!({})).is_none());
    }

    #[test]
    fn el_respaldo_solo_si_esta_configurado() {
        let chain = crate::fallback::chain(&["claude".into()]);
        assert_eq!(with_fallback(chain.clone(), &cfg("auto", "")).len(), 1);
        let ok = LocalConfig {
            url: "http://127.0.0.1:1".into(),
            ..cfg("auto", "qwen2.5:3b")
        };
        let with = with_fallback(chain.clone(), &ok);
        assert_eq!(with.last().unwrap().key(), "local");
        assert_eq!(with_fallback(with.clone(), &ok).len(), 2, "no se repite");
        assert_eq!(
            with_fallback(
                chain,
                &LocalConfig {
                    fallback: false,
                    ..ok
                }
            )
            .len(),
            1
        );
    }

    #[test]
    fn se_descarga_tras_el_tiempo_sin_uso() {
        assert!(!should_unload(120.0, 5.0));
        assert!(should_unload(301.0, 5.0));
        assert!(
            should_unload(f64::MAX, 5.0),
            "sin uso apuntado, se descarga"
        );
    }

    #[test]
    fn la_orden_de_llama_server_escucha_solo_en_local() {
        let c = LocalConfig {
            port: 9999,
            gpu_layers: 20,
            extra_args: vec!["--flash-attn".into()],
            ..cfg("llama-server", "/m/q.gguf")
        };
        let cmd = server_command(
            &c,
            &Backend::LlamaServer {
                binary: "/bin/llama-server".into(),
                model: "/m/q.gguf".into(),
            },
        )
        .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-m",
                "/m/q.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "9999",
                "-ngl",
                "20",
                "-c",
                "8192",
                "--flash-attn"
            ]
        );
        assert!(server_command(&c, &Backend::OpenAi { url: "x".into() }).is_none());
    }
}
