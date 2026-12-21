//! Codex por su app-server (`codex app-server`, JSON-RPC por stdio), que es el que manda cada
//! petición de aprobación al cliente. Trabaja con `sandbox: workspace-write` en el espacio de trabajo:
//! dentro no pregunta; fuera, la petición pasa por la puerta común.

use super::{Out, Turn, apply_keys};
use crate::gate::HookServer;
use crate::policy;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

pub fn run(turn: &Turn) -> std::io::Result<()> {
    let mut command = Command::new(crate::config::which("codex"));
    command.arg("app-server");
    // El puente de conectores, solo para esta ejecución. Codex no pregunta por sus herramientas
    // («approve»): ya pregunta el puente, por la puerta de este turno.
    let gate_server = if crate::connectors::bridge::wanted(turn) {
        Some(HookServer::start(turn.gate.clone())?)
    } else {
        None
    };
    if let Some((exe, env)) = gate_server
        .as_ref()
        .and_then(|s| crate::connectors::bridge::launch(&s.path, turn.gate.has_device()))
    {
        for setting in bridge_settings(&exe, &env) {
            command.args(["-c", &setting]);
        }
    }
    command.args(["--listen", "stdio://"]);
    apply_keys(&mut command, turn.candidate)?;
    super::die_with_parent(&mut command);
    let mut child = command
        .current_dir(turn.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| std::io::Error::new(e.kind(), format!("codex: {e}")))?;
    turn.pid.store(child.id() as i32, Ordering::SeqCst);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut send = |value: Value| -> std::io::Result<()> {
        writeln!(input, "{value}")?;
        input.flush()
    };
    let read_response =
        |id: i64, output: &mut BufReader<std::process::ChildStdout>| -> std::io::Result<Value> {
            let mut line = String::new();
            loop {
                line.clear();
                if output.read_line(&mut line)? == 0 {
                    return Ok(json!({}));
                }
                let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if event["id"] == id && event.get("method").is_none() {
                    return Ok(event["result"].clone());
                }
            }
        };

    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "clientInfo":{"name":"jarvis-zero","title":"JarvisZero","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true,"requiredHumanApproval":true}}}),
    )?;
    let _ = read_response(1, &mut output)?;
    send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}))?;
    let sandbox = if turn.tools {
        "workspace-write"
    } else {
        "read-only"
    };
    let thread_id = match turn.resume {
        Some(id) => {
            // Al retomar se vuelve a fijar el espacio de trabajo.
            send(
                json!({"jsonrpc":"2.0","id":2,"method":"thread/resume","params":{
                "threadId":id,"cwd":turn.workspace,"approvalPolicy":"on-request","sandbox":sandbox}}),
            )?;
            read_response(2, &mut output)?["thread"]["id"]
                .as_str()
                .unwrap_or(id)
                .to_string()
        }
        None => {
            let system =
                [turn.system.trim(), &super::permissions_note(turn.workspace)].join("\n\n");
            let mut params = json!({"cwd":turn.workspace,"approvalPolicy":"on-request","sandbox":sandbox,"ephemeral":false,
                "baseInstructions":system.trim()});
            if !turn.candidate.model.is_empty() {
                params["model"] = turn.candidate.model.clone().into();
            }
            send(json!({"jsonrpc":"2.0","id":2,"method":"thread/start","params":params}))?;
            read_response(2, &mut output)?["thread"]["id"]
                .as_str()
                .unwrap_or("")
                .to_string()
        }
    };
    if thread_id.is_empty() {
        let _ = child.kill();
        turn.pid.store(0, Ordering::SeqCst);
        return Err(std::io::Error::other(
            "Codex no devolvió un identificador de conversación",
        ));
    }
    turn.sink.emit(Out::Session(thread_id.clone()));
    send(
        json!({"jsonrpc":"2.0","id":3,"method":"turn/start","params":{"threadId":thread_id,"input":[{"type":"text","text":turn.prompt}]}}),
    )?;

    let mut line = String::new();
    let mut completed = false;
    let mut last_error: Option<Value> = None;
    loop {
        line.clear();
        if output.read_line(&mut line)? == 0 {
            break;
        }
        let Ok(event) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let method = event["method"].as_str().unwrap_or("");
        if matches!(
            method,
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
        ) {
            let call = policy::from_codex_approval(method, &event["params"]);
            let (allow, _) = turn.gate.decide(&call);
            send(
                json!({"jsonrpc":"2.0","id":event["id"],"result":{"decision": if allow { "accept" } else { "decline" }}}),
            )?;
            continue;
        }
        if method == "mcpServer/elicitation/request" {
            // Un conector que pide datos al usuario a mitad de turno: no se atiende (sin respuesta, Codex esperaría).
            send(json!({"jsonrpc":"2.0","id":event["id"],"result":{"action":"decline"}}))?;
            continue;
        }
        match method {
            // Los deltas llegan a trozos; el mensaje completo llega en `item/completed`.
            "item/completed" if event["params"]["item"]["type"] == "agentMessage" => {
                if let Some(t) = event["params"]["item"]["text"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                {
                    turn.sink.emit(Out::Text(t.into()));
                }
            }
            "item/started" if event["params"]["item"]["type"] == "commandExecution" => {
                turn.sink.emit(Out::Tool {
                    name: "Bash".into(),
                    input: json!({"command": event["params"]["item"]["command"]}),
                });
            }
            "turn/completed" | "turn/failed" => {
                let t = &event["params"]["turn"];
                if method == "turn/failed" || t["status"] == "failed" {
                    let error = if t["error"].is_object() {
                        t["error"].clone()
                    } else {
                        last_error.take().unwrap_or_default()
                    };
                    turn.sink.emit(Out::Error(turn_error(&error)));
                    last_error = None;
                }
                completed = true;
                break;
            }
            "error" if event["params"]["willRetry"] != true => {
                last_error = Some(event["params"]["error"].clone())
            }
            _ => {}
        }
    }
    if let Some(error) = last_error {
        turn.sink.emit(Out::Error(turn_error(&error)));
    }
    // El app-server no termina solo: se cierra al acabar el turno.
    let _ = child.kill();
    let status = child.wait()?;
    turn.pid.store(0, Ordering::SeqCst);
    if !completed && !status.success() && !matches!(status.signal(), Some(9 | 15)) {
        return Err(std::io::Error::other("Codex app-server terminó con error"));
    }
    Ok(())
}

/// Ajustes `-c` de Codex para arrancar el puente (valores en TOML; una cadena JSON es TOML válido).
pub fn bridge_settings(exe: &str, env: &Value) -> Vec<String> {
    let server = crate::connectors::SERVER;
    let env_table = env
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={}", Value::String(v.as_str().unwrap_or("").into())))
        .collect::<Vec<_>>()
        .join(", ");
    vec![
        format!("mcp_servers.{server}.command={}", Value::String(exe.into())),
        format!("mcp_servers.{server}.args=[\"mcp\"]"),
        format!("mcp_servers.{server}.env={{{env_table}}}"),
        format!("mcp_servers.{server}.default_tools_approval_mode=\"approve\""),
        // La herramienta puede esperar a que el usuario confirme antes de empezar.
        format!(
            "mcp_servers.{server}.tool_timeout_sec={}",
            crate::gate::hook_timeout() + crate::gateway::DEVICE_TIMEOUT_SECONDS + 30
        ),
    ]
}

/// Texto de un error de turno. Si su código es de límite, se marca con «usage_limit» para que el
/// cambio de modelo lo reconozca aunque el mensaje venga traducido.
pub fn turn_error(error: &Value) -> String {
    let message = error["message"]
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("Codex no pudo completar la orden");
    let limit = matches!(
        error["codexErrorInfo"].as_str(),
        Some(
            "usageLimitExceeded"
                | "rateLimitExceeded"
                | "sessionBudgetExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded"
        )
    );
    if error["codexErrorInfo"] == "unauthorized" {
        format!("auth_required: {message}")
    } else if limit {
        format!("usage_limit: {message}")
    } else {
        message.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn el_puente_va_en_ajustes_de_una_ejecucion() {
        let s = super::bridge_settings(
            "/ruta con espacio/jarvis-zero",
            &serde_json::json!({"JARVIS_ZERO_GATE": "/run/x.sock"}),
        );
        assert_eq!(
            s[0],
            r#"mcp_servers.conectores.command="/ruta con espacio/jarvis-zero""#
        );
        assert_eq!(
            s[2],
            r#"mcp_servers.conectores.env={JARVIS_ZERO_GATE="/run/x.sock"}"#
        );
        assert!(s[3].ends_with(r#"="approve""#));
    }

    #[test]
    fn el_limite_se_reconoce_por_su_codigo() {
        use serde_json::json;
        let e = super::turn_error(
            &json!({"message": "Has alcanzado tu límite", "codexErrorInfo": "usageLimitExceeded"}),
        );
        assert!(crate::fallback::is_limit(&e));
        let e = super::turn_error(&json!({"message": "x", "codexErrorInfo": "unauthorized"}));
        assert!(crate::fallback::is_auth(&e));
        assert_eq!(
            super::turn_error(
                &json!({"message": "sin conexión", "codexErrorInfo": "internalServerError"})
            ),
            "sin conexión"
        );
    }
}
