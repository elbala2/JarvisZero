//! Cliente ACP (Agent Client Protocol: JSON-RPC por stdio) para los agentes que lo hablan
//! (`opencode acp`). Cada `session/request_permission` pasa por la puerta común.

use super::{Out, Turn};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

const PROMPT_ID: i64 = 3;

/// `mcp_servers`: los conectores para el agente, en la forma de ACP (`[]` si no hay).
pub fn run(
    mut command: Command,
    turn: &Turn,
    prompt: &str,
    mcp_servers: &Value,
) -> std::io::Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    super::die_with_parent(&mut command);
    let mut child = command
        .current_dir(turn.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| std::io::Error::new(e.kind(), format!("{program}: {e}")))?;
    turn.pid.store(child.id() as i32, Ordering::SeqCst);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let result = (|| -> std::io::Result<()> {
        let mut send = |value: Value| -> std::io::Result<()> {
            writeln!(input, "{value}")?;
            input.flush()
        };
        send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}}),
        )?;
        let init = read_response(1, &mut output)?;
        if let Some(e) = init.get("error") {
            return Err(std::io::Error::other(error_text(e)));
        }
        let can_load = init["result"]["agentCapabilities"]["loadSession"] == true;
        let session = match turn.resume.filter(|_| can_load) {
            Some(id) => {
                // Al cargar, el agente repite la conversación como `session/update`: se descarta.
                send(
                    json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":id,"cwd":turn.workspace,"mcpServers":mcp_servers}}),
                )?;
                if read_response(2, &mut output)?.get("error").is_some() {
                    new_session(&mut send, &mut output, turn, mcp_servers)?
                } else {
                    id.to_string()
                }
            }
            None => new_session(&mut send, &mut output, turn, mcp_servers)?,
        };
        turn.sink.emit(Out::Session(session.clone()));
        send(
            json!({"jsonrpc":"2.0","id":PROMPT_ID,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":prompt}]}}),
        )?;

        let mut text = String::new();
        let mut denied = false;
        let mut waiting: Vec<String> = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            if output.read_line(&mut line)? == 0 {
                flush(&mut text, turn);
                return Err(std::io::Error::other(format!(
                    "{program} terminó sin acabar la respuesta"
                )));
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            match msg["method"].as_str() {
                Some("session/request_permission") => {
                    let call = crate::policy::from_acp_permission(&msg["params"]);
                    let (allow, _) = turn.gate.decide(&call);
                    denied |= !allow;
                    send(
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":permission_outcome(&msg["params"]["options"], allow)}}),
                    )?;
                }
                Some("session/update") => {
                    let update = &msg["params"]["update"];
                    match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            text.push_str(update["content"]["text"].as_str().unwrap_or(""))
                        }
                        Some("tool_call") => {
                            // Lo dicho antes de la herramienta va como un mensaje aparte.
                            flush(&mut text, turn);
                            // OpenCode anuncia la orden antes de tenerla: se espera a la actualización que la trae.
                            if update["kind"] == "execute"
                                && update["rawInput"]["command"]
                                    .as_str()
                                    .unwrap_or("")
                                    .is_empty()
                            {
                                waiting
                                    .push(update["toolCallId"].as_str().unwrap_or("").to_string());
                            } else {
                                turn.sink.emit(tool_shown(update));
                            }
                        }
                        Some("tool_call_update")
                            if update["rawInput"]["command"]
                                .as_str()
                                .is_some_and(|c| !c.is_empty()) =>
                        {
                            let id = update["toolCallId"].as_str().unwrap_or("");
                            if let Some(i) = waiting.iter().position(|w| w == id) {
                                waiting.remove(i);
                                turn.sink.emit(tool_shown(update));
                            }
                        }
                        _ => {}
                    }
                }
                // Lo que este cliente no ofrece (archivos, terminal): se rechaza.
                Some(_) if msg.get("id").is_some() => {
                    send(
                        json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"no disponible"}}),
                    )?;
                }
                Some(_) => {}
                None if msg["id"] == PROMPT_ID => {
                    if let Some(e) = msg.get("error") {
                        flush(&mut text, turn);
                        turn.sink.emit(Out::Error(error_text(e)));
                    } else if text.trim().is_empty() && denied {
                        // Al denegar una herramienta, el agente corta el turno sin decir nada.
                        turn.sink.emit(Out::Text(crate::agent::DENIED_REPLY.into()));
                    } else {
                        flush(&mut text, turn);
                    }
                    return Ok(());
                }
                None => {}
            }
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    turn.pid.store(0, Ordering::SeqCst);
    result
}

fn new_session(
    send: &mut impl FnMut(Value) -> std::io::Result<()>,
    output: &mut impl BufRead,
    turn: &Turn,
    mcp_servers: &Value,
) -> std::io::Result<String> {
    send(
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":turn.workspace,"mcpServers":mcp_servers}}),
    )?;
    let r = read_response(2, output)?;
    if let Some(e) = r.get("error") {
        return Err(std::io::Error::other(error_text(e)));
    }
    r["result"]["sessionId"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| std::io::Error::other("el agente no devolvió un identificador de sesión"))
}

fn read_response(id: i64, output: &mut impl BufRead) -> std::io::Result<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        if output.read_line(&mut line)? == 0 {
            return Err(std::io::Error::other("el agente se cerró sin responder"));
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if msg["id"] == id && msg.get("method").is_none() {
            return Ok(msg);
        }
    }
}

fn flush(text: &mut String, turn: &Turn) {
    if !text.trim().is_empty() {
        turn.sink.emit(Out::Text(text.trim().to_string()));
    }
    text.clear();
}

/// El mensaje de un error JSON-RPC con sus datos (ahí suele venir el motivo real, p. ej. la cuota).
pub fn error_text(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("error");
    match &error["data"] {
        Value::Null => message.to_string(),
        Value::String(s) => format!("{message}: {s}"),
        data => format!("{message}: {data}"),
    }
}

/// Permitir una vez o rechazar una vez. Nunca «siempre»: cada petición se vuelve a filtrar.
pub fn permission_outcome(options: &Value, allow: bool) -> Value {
    let kind = if allow { "allow_once" } else { "reject_once" };
    match options
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["kind"] == kind)
        .and_then(|o| o["optionId"].as_str())
    {
        Some(id) => json!({"outcome":"selected","optionId":id}),
        None => json!({"outcome":"cancelled"}),
    }
}

fn tool_shown(update: &Value) -> Out {
    let raw = &update["rawInput"];
    if update["kind"] == "execute" || update["rawInput"]["command"].is_string() {
        return Out::Tool {
            name: "Bash".into(),
            input: json!({"command": raw["command"].as_str().or(update["title"].as_str()).unwrap_or("")}),
        };
    }
    let name = update["name"]
        .as_str()
        .or(update["title"].as_str())
        .unwrap_or("")
        .to_string();
    Out::Tool {
        name,
        input: if raw.is_object() {
            raw.clone()
        } else {
            json!({})
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nunca_contesta_siempre() {
        let options = json!([{"optionId":"once","kind":"allow_once"},{"optionId":"always","kind":"allow_always"},{"optionId":"reject","kind":"reject_once"}]);
        assert_eq!(
            permission_outcome(&options, true),
            json!({"outcome":"selected","optionId":"once"})
        );
        assert_eq!(
            permission_outcome(&options, false),
            json!({"outcome":"selected","optionId":"reject"})
        );
        assert_eq!(
            permission_outcome(&json!([{"optionId":"a","kind":"allow_always"}]), true),
            json!({"outcome":"cancelled"})
        );
    }

    #[test]
    fn el_error_lleva_sus_datos() {
        assert_eq!(
            error_text(&json!({"message":"Internal error","data":"quota exceeded"})),
            "Internal error: quota exceeded"
        );
    }
}
