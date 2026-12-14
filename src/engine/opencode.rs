//! OpenCode como agente ACP (`opencode acp`). Su configuración va en `OPENCODE_CONFIG_CONTENT`
//! (no toca archivos del espacio de trabajo): leer pasa solo y todo lo demás es `ask`, que llega como
//! `session/request_permission` y lo decide la puerta común. Comprobado con opencode 2.4.3: sin
//! reglas `ask`, OpenCode lo permite todo sin preguntar.

use super::{Turn, apply_keys};
use serde_json::{Value, json};
use std::process::Command;

pub fn config(model: &str, tools: bool) -> Value {
    // Para los resúmenes, ninguna herramienta (ni leer).
    let rules = if tools {
        json!([{"action":"*","resource":"*","effect":"ask"},{"action":"read","resource":"*","effect":"allow"}])
    } else {
        json!([{"action":"*","resource":"*","effect":"deny"}])
    };
    let mut config = json!({"$schema":"https://opencode.ai/config.json","permissions":rules});
    if !model.is_empty() {
        config["model"] = model.into();
    }
    config
}

pub fn run(turn: &Turn) -> std::io::Result<()> {
    let mut command = Command::new(crate::config::which("opencode"));
    command.arg("acp").env(
        "OPENCODE_CONFIG_CONTENT",
        config(&turn.candidate.model, turn.tools).to_string(),
    );
    apply_keys(&mut command, turn.candidate)?;
    let prompt = super::first_message(turn, &super::permissions_note(turn.workspace));
    // El puente de conectores, con la puerta de este turno para sus preguntas.
    let gate_server = if crate::connectors::bridge::wanted(turn) {
        Some(crate::gate::HookServer::start(turn.gate.clone())?)
    } else {
        None
    };
    let servers = gate_server
        .as_ref()
        .and_then(|s| crate::connectors::bridge::launch(&s.path, turn.gate.has_device()))
        .map(|(exe, env)| acp_servers(&exe, &env))
        .unwrap_or_else(|| json!([]));
    super::acp_client::run(command, turn, &prompt, &servers)
}

/// El puente en la forma de ACP: `env` es una lista de `{name, value}`.
pub fn acp_servers(exe: &str, env: &Value) -> Value {
    let env: Vec<Value> = env
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| json!({"name": k, "value": v}))
        .collect();
    json!([{"name": crate::connectors::SERVER, "command": exe, "args": ["mcp"], "env": env}])
}

#[cfg(test)]
mod tests {
    #[test]
    fn pregunta_todo_salvo_leer() {
        let c = super::config("opencode/x", true);
        assert_eq!(c["model"], "opencode/x");
        let rules = c["permissions"].as_array().unwrap();
        assert!(
            rules
                .iter()
                .all(|r| r["effect"] != "allow" || r["action"] == "read")
        );
        assert!(
            super::config("", false)["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["effect"] == "deny")
        );
    }
}
