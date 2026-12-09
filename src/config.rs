//! Configuración (`~/.config/jarvis-zero/config.toml`, o la ruta de `JARVIS_ZERO_CONFIG`) y rutas.
//!
//! ```toml
//! # Modelos por prioridad: «programa:modelo». Se usa el primero que no haya llegado a su límite.
//! models = ["claude:opus", "codex", "antigravity:gemini-4-hydrogen-medium", "opencode:opencode/deepseek-v4.1-flash-free"]
//! cooldown_minutes = 30   # cuánto se deja sin probar un modelo agotado
//! confirm_seconds = 55    # plazo para responder a una confirmación (después es «no»)
//! system_prompt = ""      # instrucciones de sistema por defecto (un cliente ACP puede mandar las suyas)
//! ```

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub models: Vec<String>,
    pub cooldown_minutes: f64,
    pub confirm_seconds: u64,
    pub system_prompt: String,
}

impl Default for Config {
    fn default() -> Self {
        Config { models: vec!["claude".into()], cooldown_minutes: 30.0, confirm_seconds: 55, system_prompt: String::new() }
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
    let models: Vec<String> = match table.get("models") {
        Some(toml::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).map(String::from).collect(),
        // También «a, b, c», como `[ia] modelos` de Jarvis.
        Some(toml::Value::String(s)) => s.split(',').map(|m| m.trim().to_string()).collect(),
        _ => Vec::new(),
    };
    if !models.is_empty() {
        cfg.models = models;
    }
    if let Some(v) = table.get("cooldown_minutes").and_then(|v| v.as_float().or(v.as_integer().map(|i| i as f64))) {
        cfg.cooldown_minutes = v;
    }
    if let Some(v) = table.get("confirm_seconds").and_then(|v| v.as_integer()) {
        cfg.confirm_seconds = v.max(5) as u64;
    }
    if let Some(v) = table.get("system_prompt").and_then(|v| v.as_str()) {
        cfg.system_prompt = v.to_string();
    }
    cfg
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
    let mut dirs: Vec<PathBuf> = std::env::var("PATH").unwrap_or_default().split(':').map(PathBuf::from).collect();
    dirs.extend([home().join(".local/bin"), home().join(".opencode/bin"), home().join(".npm-global/bin")]);
    dirs.into_iter().map(|d| d.join(program)).find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from(program))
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
}
