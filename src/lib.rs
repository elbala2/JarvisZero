//! JarvisZero como librería: el motor monousuario (modelos, permisos, conectores, gateway). Lo usan el
//! binario `jarvis-zero` y el servidor multiusuario y multiagente JarvisAgents (`jarvis-agents`).

pub mod acp_server;
pub mod agent;
pub mod config;
pub mod connectors;
pub mod engine;
pub mod fallback;
pub mod gate;
pub mod gateway;
pub mod harness;
pub mod local;
pub mod node;
pub mod policy;
pub mod providers;
pub mod terminal;

const HELP: &str = "JarvisZero: Claude Code, Codex, Antigravity y OpenCode con los mismos permisos y cambio automático de modelo.

Uso:
  jarvis-zero run [-C carpeta] [-m modelos] [-s sesión] [orden…]
        Sin orden, conversación en la terminal (una orden por línea).
        -m: lista por prioridad, p. ej. \"claude:opus, codex, opencode:opencode/deepseek-v4.1-flash-free\"
  jarvis-zero acp        Servidor ACP por stdio (para Jarvis, Zed u otros clientes ACP)
  jarvis-zero models [-m lista] [--json]
                         La lista de modelos y cuáles están agotados
  jarvis-zero providers  Los proveedores (list, models, setup, key; --json)
  jarvis-zero connectors Los conectores (list, add, login, logout, remove, search; --json)
  jarvis-zero gateway [token [--rotate]]
                         Servidor para la app del móvil (WebSocket y API compatible con OpenAI)
  jarvis-zero node --server wss://… [--token-file f] [--name pc]
                         Conecta este PC a un servidor (jarvis-hub) como nodo: ofrece sus
                         herramientas y su modelo local al asistente del servidor
  jarvis-zero local      El modelo local bajo demanda (status, start, stop, ask; --json)
  jarvis-zero mcp        El puente de conectores (lo arrancan los programas; uso interno)
  jarvis-zero hook --gate <socket> [--format claude|agy]
        Lo llaman los programas antes de cada herramienta (uso interno)

Configuración: ~/.config/jarvis-zero/config.toml (o JARVIS_ZERO_CONFIG).";

/// `jarvis-zero models [-m lista] [--json]`: la lista por prioridad y cuáles están agotados.
fn models(args: &[String]) -> i32 {
    let cfg = config::load();
    let list: Vec<String> = match args
        .iter()
        .position(|a| a == "-m")
        .and_then(|i| args.get(i + 1))
    {
        Some(m) => m
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        None => cfg.models.clone(),
    };
    let exhausted = fallback::exhausted();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let rows: Vec<(String, Option<f64>)> = local::with_fallback(fallback::chain(&list), &cfg.local)
        .iter()
        .map(|c| {
            (
                c.key(),
                exhausted
                    .get(&c.key())
                    .and_then(|v| v.as_f64())
                    .filter(|u| *u > now),
            )
        })
        .collect();
    if args.iter().any(|a| a == "--json") {
        let models: Vec<serde_json::Value> = rows
            .iter()
            .map(|(key, until)| serde_json::json!({"model": key, "exhaustedUntil": until}))
            .collect();
        println!("{}", serde_json::json!({"ok": true, "models": models}));
        return 0;
    }
    for (i, (key, until)) in rows.iter().enumerate() {
        let state = match until {
            Some(until) => format!(
                "agotado (se vuelve a probar en {} min)",
                ((until - now) / 60.0).ceil()
            ),
            None => "disponible".into(),
        };
        println!("{}. {:<50} {state}", i + 1, key);
    }
    0
}

/// La línea de órdenes de `jarvis-zero` (también la usa `jarvis-agents` para lanzar el motor de cada usuario y agente).
pub fn cli(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or(&[]).to_vec();
    match args.first().map(String::as_str) {
        Some("run") => terminal::run(&rest),
        Some("acp") => acp_server::serve(),
        Some("hook") => gate::hook_command(&rest),
        Some("models") => models(&rest),
        Some("providers") => providers::command(&rest),
        Some("connectors") => connectors::command(&rest),
        Some("gateway") => gateway::command(&rest),
        Some("node") => node::command(&rest),
        Some("local") => local::command(&rest),
        Some("mcp") => connectors::bridge::serve(),
        Some("-h" | "--help" | "help") | None => {
            println!("{HELP}");
            0
        }
        Some(other) => {
            eprintln!("jarvis-zero: orden desconocida «{other}»\n\n{HELP}");
            2
        }
    }
}
