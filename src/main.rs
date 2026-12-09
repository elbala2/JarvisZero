//! JarvisZero: una capa común por debajo de Claude Code, Codex, Antigravity y OpenCode. Usa sus
//! aplicaciones de terminal (con la cuenta de cada una, no solo por API), les aplica la misma política
//! de permisos y, cuando una llega a su límite o deja de funcionar, pasa a la siguiente de la lista.

mod acp_server;
mod agent;
mod config;
mod engine;
mod fallback;
mod gate;
mod policy;
mod terminal;

const HELP: &str = "JarvisZero: Claude Code, Codex, Antigravity y OpenCode con los mismos permisos y cambio automático de modelo.

Uso:
  jarvis-zero run [-C carpeta] [-m modelos] [-s sesión] [orden…]
        Sin orden, conversación en la terminal (una orden por línea).
        -m: lista por prioridad, p. ej. \"claude:opus, codex, opencode:opencode/deepseek-v4.1-flash-free\"
  jarvis-zero acp        Servidor ACP por stdio (para Jarvis, Zed u otros clientes ACP)
  jarvis-zero models     La lista de modelos y cuáles están agotados
  jarvis-zero hook --gate <socket> [--format claude|agy]
        Lo llaman los programas antes de cada herramienta (uso interno)

Configuración: ~/.config/jarvis-zero/config.toml (o JARVIS_ZERO_CONFIG).";

fn models() -> i32 {
    let cfg = config::load();
    let exhausted = fallback::exhausted();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    for (i, c) in fallback::chain(&cfg.models).iter().enumerate() {
        let state = match exhausted.get(&c.key()).and_then(|v| v.as_f64()) {
            Some(until) => format!("agotado (se vuelve a probar en {} min)", ((until - now) / 60.0).ceil()),
            None => "disponible".into(),
        };
        println!("{}. {:<50} {state}", i + 1, c.key());
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]).to_vec();
    let code = match args.first().map(String::as_str) {
        Some("run") => terminal::run(&rest),
        Some("acp") => acp_server::serve(),
        Some("hook") => gate::hook_command(&rest),
        Some("models") => models(),
        Some("-h" | "--help" | "help") | None => {
            println!("{HELP}");
            0
        }
        Some(other) => {
            eprintln!("jarvis-zero: orden desconocida «{other}»\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}
