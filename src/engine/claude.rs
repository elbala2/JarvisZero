//! Claude Code (`claude -p … --output-format stream-json`). Los permisos van por un hook
//! `PreToolUse` puesto con `--settings` solo para esa ejecución (no toca archivos del espacio de
//! trabajo) que llama a `jarvis-zero hook`.

use super::{Out, Turn, apply_keys, run_json_lines};
use crate::gate::HookServer;
use serde_json::{Value, json};
use std::process::Command;

/// `bridge`: la orden y el entorno del puente de conectores (si hay conectores y herramientas).
pub fn args(turn: &Turn, hook_command: &str, bridge: Option<&(String, Value)>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        turn.prompt,
        "--output-format",
        "stream-json",
        "--verbose",
    ]
    .map(String::from)
    .to_vec();
    if turn.resume.is_none() {
        let system = [turn.system.trim(), &super::permissions_note(turn.workspace)].join("\n\n");
        args.extend(["--append-system-prompt".into(), system.trim().to_string()]);
    }
    if !turn.candidate.model.is_empty() {
        args.extend(["--model".into(), turn.candidate.model.clone()]);
    }
    if !turn.tools {
        // El resumen no necesita herramientas, y lo que resume no debe poder usarlas.
        args.extend([
            "--tools".into(),
            String::new(),
            "--strict-mcp-config".into(),
        ]);
    }
    // Sin la memoria propia de Claude: la memoria es el cerebro del agente (su contexto en git).
    let settings = json!({"autoMemoryEnabled": false, "hooks": {"PreToolUse": [{"matcher": ".*", "hooks": [
        {"type": "command", "command": hook_command, "timeout": crate::gate::hook_timeout()}]}]}});
    args.extend(["--settings".into(), settings.to_string()]);
    if let Some((exe, env)) = bridge {
        let servers = json!({"mcpServers": {crate::connectors::SERVER: {"type": "stdio", "command": exe, "args": ["mcp"], "env": env}}});
        args.extend(["--mcp-config".into(), servers.to_string()]);
    }
    if let Some(id) = turn.resume {
        args.extend(["--resume".into(), id.into()]);
    }
    args
}

pub fn run(turn: &Turn) -> std::io::Result<()> {
    let server = HookServer::start(turn.gate.clone())?;
    let hook = format!(
        "{} hook --format claude --gate {}",
        shell_quote(&std::env::current_exe()?.to_string_lossy()),
        shell_quote(&server.path.to_string_lossy())
    );
    let mut command = Command::new(crate::config::which("claude"));
    // Para que otros filtros que haya en la carpeta (el `jarvis-confirm` de Jarvis) sepan que
    // JarvisZero ya decide y no pregunten dos veces.
    command.env("JARVIS_ZERO_GATE", &server.path);
    let bridge = crate::connectors::bridge::launch(&server.path, turn.gate.has_device())
        .filter(|_| turn.tools);
    command.args(args(turn, &hook, bridge.as_ref()));
    apply_keys(&mut command, turn.candidate)?;
    run_json_lines(command, turn, |ev| {
        for out in parse(ev) {
            turn.sink.emit(out);
        }
    })
}

/// Un evento de `stream-json`.
pub fn parse(ev: &Value) -> Vec<Out> {
    let mut out: Vec<Out> = ev["session_id"]
        .as_str()
        .map(|id| Out::Session(id.into()))
        .into_iter()
        .collect();
    match ev["type"].as_str() {
        Some("assistant") if ev["error"] == "rate_limit" => {
            let t = ev
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push(Out::Error(format!("rate_limit: {t}")));
        }
        // Sin sesión iniciada, Claude lo cuenta como si fuera un mensaje suyo: es un fallo, no una respuesta.
        Some("assistant") if matches!(ev["error"].as_str(), Some("authentication_failed" | "oauth_org_not_allowed")) => {
            let t = ev
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push(Out::Error(format!("auth_required: {t}")));
        }
        Some("assistant") => {
            for block in ev
                .pointer("/message/content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match block["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = block["text"].as_str().filter(|t| !t.trim().is_empty()) {
                            out.push(Out::Text(t.into()));
                        }
                    }
                    Some("tool_use") => out.push(Out::Tool {
                        name: block["name"].as_str().unwrap_or("").into(),
                        input: block.get("input").cloned().unwrap_or(json!({})),
                    }),
                    _ => {}
                }
            }
        }
        Some("result") if ev["is_error"] == true => {
            let why = ev["result"]
                .as_str()
                .or(ev["subtype"].as_str())
                .unwrap_or("error");
            out.push(Out::Error(why.into()));
        }
        _ => {}
    }
    out
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sin_sesion_es_un_fallo_y_no_una_respuesta() {
        // Tal como lo escribe Claude Code 2.1.353 sin sesión iniciada.
        let ev = json!({"type": "assistant", "error": "authentication_failed", "message": {"model": "<synthetic>",
            "content": [{"type": "text", "text": "Not logged in · Please run /login"}]}});
        let out = parse(&ev);
        assert!(matches!(&out[0], Out::Error(e) if crate::fallback::is_auth(e)), "{out:?}");
    }

    #[test]
    fn lee_texto_herramientas_y_limites() {
        let ev = json!({"type": "assistant", "session_id": "s1", "message": {"content": [
            {"type": "text", "text": "Hola"}, {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]}});
        assert_eq!(
            parse(&ev),
            [
                Out::Session("s1".into()),
                Out::Text("Hola".into()),
                Out::Tool {
                    name: "Bash".into(),
                    input: json!({"command": "ls"})
                }
            ]
        );
        let limit = json!({"type": "assistant", "error": "rate_limit", "message": {"content": [{"type": "text", "text": "You've hit your limit"}]}});
        assert!(crate::fallback::is_limit(match &parse(&limit)[0] {
            Out::Error(e) => e,
            _ => "",
        }));
    }

    #[test]
    fn comillas_seguras() {
        assert_eq!(shell_quote("/a b/c'd"), r"'/a b/c'\''d'");
    }
}
