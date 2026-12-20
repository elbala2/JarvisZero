//! Configuración (`~/.config/jarvis-zero/config.toml`, o la ruta de `JARVIS_ZERO_CONFIG`) y rutas.
//!
//! ```toml
//! # Modelos por prioridad: «programa:modelo». Se usa el primero que no haya llegado a su límite.
//! models = ["claude:opus", "codex", "antigravity:gemini-4-hydrogen-medium", "opencode:opencode/deepseek-v4.1-flash-free"]
//! cooldown_minutes = 30   # cuánto se deja sin probar un modelo agotado
//! confirm_seconds = 180   # plazo para responder a una confirmación (después es «no»)
//! system_prompt = ""      # instrucciones de sistema por defecto (un cliente ACP puede mandar las suyas)
//! permissions = "ask"     # ask: lo que toque preguntar se pregunta; deny: se deniega sin preguntar
//!
//! [gateway]               # `jarvis-zero gateway`: el puente para la app del móvil
//! listen = "0.0.0.0:8765" # dirección y puerto (por defecto, toda la red local)
//! allow_public = false    # aceptar conexiones de fuera de la red local (no recomendado)
//! workspace = ""          # carpeta de trabajo de las sesiones del móvil (vacío = la carpeta personal)
//! models = []             # lista propia de modelos para el móvil (vacía = `models`)
//! system_prompt = ""      # instrucciones añadidas para el móvil
//! device_tools = true     # ofrecer al modelo las herramientas del móvil
//! browser_tools = true    # ofrecer al modelo las del navegador FlameBird, con su arnés
//!
//! [harness]               # el arnés: ajusta la política de permisos (ver `harness`)
//! profile = "estandar"    # estandar | solo_lectura | estricto | autonomo
//! allow = []              # reglas «Herramienta» o «Herramienta(patrón)» que se permiten
//! ask = []                # que se preguntan siempre
//! deny = []               # que se deniegan
//!
//! [local]                 # modelo local bajo demanda (modelo «local» de la lista)
//! backend = "auto"        # auto | llama-server | ollama | openai
//! model = ""              # llama-server: ruta del .gguf; ollama: nombre («qwen2.5:3b»); openai: nombre
//! idle_minutes = 5        # se descarga tras este tiempo sin peticiones
//! fallback = true         # añadirlo al final de la lista como respaldo si está configurado
//! ```

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub models: Vec<String>,
    pub cooldown_minutes: f64,
    pub confirm_seconds: u64,
    pub system_prompt: String,
    /// «ask» (preguntar lo que toque) o «deny» (denegar sin preguntar todo lo que habría que preguntar).
    pub permissions: String,
    pub gateway: GatewayConfig,
    pub local: LocalConfig,
    /// El arnés: reglas y perfil encima de la política común.
    pub harness: crate::harness::Harness,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            models: vec!["claude".into()],
            cooldown_minutes: 30.0,
            confirm_seconds: 180,
            system_prompt: String::new(),
            permissions: "ask".into(),
            gateway: GatewayConfig::default(),
            local: LocalConfig::default(),
            harness: crate::harness::Harness::default(),
        }
    }
}

/// `[gateway]`: el servidor para la app del móvil ([`crate::gateway`]).
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayConfig {
    pub listen: String,
    pub allow_public: bool,
    pub workspace: String,
    pub models: Vec<String>,
    pub system_prompt: String,
    /// Ofrecer al modelo las herramientas del móvil (`movil__…`).
    pub device_tools: bool,
    /// Ofrecer al modelo las herramientas del navegador FlameBird (`navegador__…`), con su arnés.
    pub browser_tools: bool,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        GatewayConfig {
            listen: "0.0.0.0:8765".into(),
            allow_public: false,
            workspace: String::new(),
            models: Vec::new(),
            system_prompt: String::new(),
            device_tools: true,
            browser_tools: true,
        }
    }
}

/// `[local]`: el modelo local bajo demanda ([`crate::local`]).
#[derive(Clone, Debug, PartialEq)]
pub struct LocalConfig {
    /// «auto», «llama-server», «ollama» u «openai» (un servidor compatible que ya esté en marcha).
    pub backend: String,
    /// llama-server: ruta del archivo GGUF; ollama: nombre del modelo; openai: nombre que se manda.
    pub model: String,
    /// Puerto de llama-server (solo escucha en 127.0.0.1).
    pub port: u16,
    /// Para «openai»: la URL base (p. ej. `http://127.0.0.1:8080/v1`). Para «ollama», vacía = la de siempre.
    pub url: String,
    pub idle_minutes: f64,
    /// Capas en la GPU (llama-server `-ngl`).
    pub gpu_layers: u32,
    /// Tamaño de contexto (llama-server `-c`).
    pub context: u32,
    /// Ruta de llama-server u ollama si no están en el PATH.
    pub command: String,
    pub extra_args: Vec<String>,
    /// Añadir «local» al final de la lista de modelos como respaldo (si hay modelo configurado).
    pub fallback: bool,
    /// Cuánto se espera a que cargue el modelo.
    pub start_seconds: u64,
}

impl Default for LocalConfig {
    fn default() -> Self {
        LocalConfig {
            backend: "auto".into(),
            model: String::new(),
            port: 8766,
            url: String::new(),
            idle_minutes: 5.0,
            gpu_layers: 99,
            context: 8192,
            command: String::new(),
            extra_args: Vec::new(),
            fallback: true,
            start_seconds: 120,
        }
    }
}

fn number(v: &toml::Value) -> Option<f64> {
    v.as_float().or(v.as_integer().map(|i| i as f64))
}

fn strings(v: Option<&toml::Value>) -> Vec<String> {
    match v {
        Some(toml::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str())
            .map(String::from)
            .collect(),
        Some(toml::Value::String(s)) => s
            .split(',')
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn config_path() -> PathBuf {
    match std::env::var("JARVIS_ZERO_CONFIG") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => xdg("XDG_CONFIG_HOME", ".config").join("jarvis-zero/config.toml"),
    }
}

pub fn load() -> Config {
    let text = std::fs::read_to_string(config_path()).unwrap_or_default();
    parse(&text)
}

pub fn parse(text: &str) -> Config {
    let table: toml::Table = toml::from_str(text).unwrap_or_default();
    let mut cfg = Config::default();
    // También «a, b, c», como `[ia] modelos` de Jarvis.
    let models = strings(table.get("models"));
    if !models.is_empty() {
        cfg.models = models;
    }
    if let Some(v) = table
        .get("cooldown_minutes")
        .and_then(|v| v.as_float().or(v.as_integer().map(|i| i as f64)))
    {
        cfg.cooldown_minutes = v;
    }
    if let Some(v) = table.get("confirm_seconds").and_then(|v| v.as_integer()) {
        cfg.confirm_seconds = v.max(5) as u64;
    }
    if let Some(v) = table.get("system_prompt").and_then(|v| v.as_str()) {
        cfg.system_prompt = v.to_string();
    }
    if let Some(v) = table.get("permissions").and_then(|v| v.as_str()) {
        cfg.permissions = v.trim().to_lowercase();
    }
    if let Some(g) = table.get("gateway").and_then(|v| v.as_table()) {
        let gw = &mut cfg.gateway;
        let text = |k: &str| g.get(k).and_then(|v| v.as_str()).map(String::from);
        if let Some(v) = text("listen").filter(|v| !v.trim().is_empty()) {
            gw.listen = v;
        }
        if let Some(v) = g.get("allow_public").and_then(|v| v.as_bool()) {
            gw.allow_public = v;
        }
        gw.workspace = text("workspace").unwrap_or_default();
        gw.models = strings(g.get("models"));
        gw.system_prompt = text("system_prompt").unwrap_or_default();
        if let Some(v) = g.get("device_tools").and_then(|v| v.as_bool()) {
            gw.device_tools = v;
        }
        if let Some(v) = g.get("browser_tools").and_then(|v| v.as_bool()) {
            gw.browser_tools = v;
        }
    }
    if let Some(h) = table.get("harness").and_then(|v| v.as_table()) {
        cfg.harness = crate::harness::Harness::from_table(h);
    }
    if let Some(l) = table.get("local").and_then(|v| v.as_table()) {
        let lc = &mut cfg.local;
        let text = |k: &str| l.get(k).and_then(|v| v.as_str()).map(String::from);
        if let Some(v) = text("backend").filter(|v| !v.trim().is_empty()) {
            lc.backend = v.trim().to_lowercase();
        }
        lc.model = text("model")
            .map(|m| expand_home(m.trim()))
            .unwrap_or_default();
        lc.url = text("url")
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        lc.command = text("command")
            .map(|c| expand_home(c.trim()))
            .unwrap_or_default();
        lc.extra_args = strings(l.get("extra_args"));
        if let Some(v) = l
            .get("port")
            .and_then(|v| v.as_integer())
            .filter(|p| (1..=65535).contains(p))
        {
            lc.port = v as u16;
        }
        if let Some(v) = l.get("idle_minutes").and_then(number).filter(|v| *v > 0.0) {
            lc.idle_minutes = v;
        }
        if let Some(v) = l
            .get("gpu_layers")
            .and_then(|v| v.as_integer())
            .filter(|v| *v >= 0)
        {
            lc.gpu_layers = v as u32;
        }
        if let Some(v) = l
            .get("context")
            .and_then(|v| v.as_integer())
            .filter(|v| *v >= 512)
        {
            lc.context = v as u32;
        }
        if let Some(v) = l.get("fallback").and_then(|v| v.as_bool()) {
            lc.fallback = v;
        }
        if let Some(v) = l
            .get("start_seconds")
            .and_then(|v| v.as_integer())
            .filter(|v| *v > 0)
        {
            lc.start_seconds = v as u64;
        }
    }
    cfg
}

/// `~/algo` → la carpeta personal delante.
pub fn expand_home(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest).to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var(var) {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => home().join(fallback),
    }
}

/// Sesiones y modelos agotados (sobreviven entre ejecuciones).
pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("jarvis-zero")
}

pub fn runtime_dir() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => std::env::temp_dir(),
    }
}

/// Ruta de un programa: la del PATH o, si no está, las carpetas habituales de instalación de usuario
/// (un servicio puede arrancar sin ellas en el PATH).
pub fn which(program: &str) -> PathBuf {
    let mut dirs: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(PathBuf::from)
        .collect();
    dirs.extend([
        home().join(".local/bin"),
        home().join(".opencode/bin"),
        home().join(".npm-global/bin"),
    ]);
    dirs.into_iter()
        .map(|d| d.join(program))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(program))
}

/// Pruebas: el estado va a una carpeta temporal, la misma para todas y fijada una sola vez (si cada
/// prueba pusiera la suya, se pisarían entre hilos).
#[cfg(test)]
pub fn test_state_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("jz-test-state-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: se fija una sola vez, antes de que ninguna prueba lea el estado.
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };
        dir
    })
    .clone()
}

#[cfg(test)]
mod tests {
    #[test]
    fn lee_la_lista_como_tabla_o_como_texto() {
        let a = super::parse("models = ['claude:opus', 'codex']\nconfirm_seconds = 30");
        assert_eq!(a.models, ["claude:opus", "codex"]);
        assert_eq!(a.confirm_seconds, 30);
        let b = super::parse("models = 'claude:haiku, opencode:a/b'\ncooldown_minutes = 5");
        assert_eq!(b.models, ["claude:haiku", "opencode:a/b"]);
        assert_eq!(b.cooldown_minutes, 5.0);
        assert_eq!(super::parse("").models, ["claude"]);
    }

    #[test]
    fn lee_el_gateway_y_el_modelo_local() {
        let c = super::parse(
            "[gateway]\nlisten = '127.0.0.1:9000'\nmodels = 'local, claude'\n[local]\nbackend = 'Ollama'\nmodel = 'qwen2.5:3b'\nidle_minutes = 2\nfallback = false",
        );
        assert_eq!(c.gateway.listen, "127.0.0.1:9000");
        assert_eq!(c.gateway.models, ["local", "claude"]);
        assert!(!c.gateway.allow_public);
        assert_eq!(c.local.backend, "ollama");
        assert_eq!(c.local.idle_minutes, 2.0);
        assert!(!c.local.fallback);
        let d = super::parse("");
        assert_eq!(d.gateway.listen, "0.0.0.0:8765");
        assert_eq!(d.local.idle_minutes, 5.0);
        assert!(d.local.model.is_empty() && d.local.fallback);
    }
}
