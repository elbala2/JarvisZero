//! Antigravity (`agy -p … --output-format stream-json`). Sus permisos van por el hook `PreToolUse`
//! de `<espacio de trabajo>/.agents/hooks.json`, que llama a `jarvis-zero hook --format agy`.
//!
//! Comprobado con agy 1.5.24: sin ese hook agy ejecuta órdenes por su cuenta, y solo frena con `deny`.
//! Así que si no se puede dejar puesto (la carpeta no es de confianza para agy o no se puede
//! escribir), va en modo `plan` (falla cerrado).

use super::{Out, Turn, apply_keys, run_json_lines};
use crate::gate::HookServer;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// Su propia lista de bloqueos, solo para esa ejecución: gana incluso a una aprobación del hook.
const DENY: &[&str] = &[
    "command(rm -rf /)",
    "command(rm -rf ~)",
    "command(mkfs)",
    "command(sudo rm -rf)",
];

/// Deja el hook puesto. Devuelve el motivo si no se puede (y entonces va en modo `plan`).
pub fn guard(home: &Path, workspace: &Path, hook_command: &str) -> Result<(), String> {
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    let trusted: Value = std::fs::read_to_string(&settings)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let same = |p: &str| {
        Path::new(p) == workspace
            || std::fs::canonicalize(p).ok() == std::fs::canonicalize(workspace).ok()
    };
    if !trusted["trustedWorkspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(same)
    {
        return Err(format!(
            "{} no es de confianza para Antigravity (trustedWorkspaces)",
            workspace.display()
        ));
    }
    let config = json!({"jarvis-zero": {"PreToolUse": [{"matcher": ".*", "hooks": [
        {"type": "command", "command": hook_command, "timeout": crate::gate::hook_timeout()}]}]}});
    let file = workspace.join(".agents/hooks.json");
    std::fs::create_dir_all(file.parent().unwrap())
        .and_then(|_| std::fs::write(&file, config.to_string()))
        .map_err(|e| e.to_string())?;
    let written: Option<Value> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    if written.as_ref() != Some(&config) {
        return Err("no se ha podido escribir .agents/hooks.json".into());
    }
    Ok(())
}

/// Antigravity solo lee conectores de su configuración global (`~/.gemini/config/mcp_config.json`):
/// se registra el puente con su propia orden (`agy mcp add`) si hay conectores, y se quita si no.
/// La puerta del turno le llega por la variable `JARVIS_ZERO_GATE` que hereda de agy; si agy no se
/// la pasara, el puente deniega todo lo que no sea de solo lectura (falla cerrado).
pub fn ensure_bridge(home: &Path, device: bool) -> Result<(), String> {
    let server = crate::connectors::SERVER;
    let file = home.join(".gemini/config/mcp_config.json");
    let current: Value = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let entry = &current["mcpServers"][server];
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let wanted = device || !crate::connectors::load().is_empty();
    let agy = crate::config::which("agy");
    let run = |args: &[&str]| -> Result<(), String> {
        let out = Command::new(&agy)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    };
    match (wanted, entry.is_object()) {
        (true, _) if entry["command"] == exe.as_str() && entry["args"] == json!(["mcp"]) => Ok(()),
        (true, _) => run(&["mcp", "add", server, "--", &exe, "mcp"]),
        (false, true) => run(&["mcp", "remove", server]),
        (false, false) => Ok(()),
    }
}

pub fn args(
    prompt: &str,
    model: &str,
    resume: Option<&str>,
    guarded: bool,
    api: bool,
) -> Vec<String> {
    let mut args: Vec<String> = ["-p", prompt, "--output-format", "stream-json"]
        .map(String::from)
        .to_vec();
    if !guarded {
        args.extend(["--mode".into(), "plan".into()]);
    }
    let mut settings = json!({"permissions": {"deny": DENY}});
    if api {
        settings["modelProvider"] = json!("gemini");
    }
    args.extend(["--settings".into(), settings.to_string()]);
    if !model.is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    if let Some(id) = resume {
        args.extend(["--conversation".into(), id.into()]);
    }
    args
}

pub fn run(turn: &Turn) -> std::io::Result<()> {
    let server = HookServer::start(turn.gate.clone())?;
    let hook = format!(
        "{} hook --format agy --gate {}",
        super::claude::shell_quote(&std::env::current_exe()?.to_string_lossy()),
        super::claude::shell_quote(&server.path.to_string_lossy())
    );
    let guarded = turn.tools
        && match guard(&crate::config::home(), turn.workspace, &hook) {
            Ok(()) => true,
            Err(why) => {
                eprintln!("jarvis-zero: Antigravity en modo plan: {why}");
                false
            }
        };
    let note = if guarded {
        super::permissions_note(turn.workspace)
    } else {
        "Importante: con este programa no ejecutes ninguna orden; responde directamente. Si te piden hacer algo en el ordenador, di que ahora no puedes.".into()
    };
    if guarded && let Err(why) = ensure_bridge(&crate::config::home(), turn.gate.has_device()) {
        eprintln!("jarvis-zero: Antigravity sin conectores: {why}");
    }
    let prompt = super::first_message(turn, &note);
    let mut command = Command::new(crate::config::which("agy"));
    // Para que otros filtros que haya en la carpeta (el `jarvis-confirm` de Jarvis) sepan que
    // JarvisZero ya decide y no pregunten dos veces.
    command.env("JARVIS_ZERO_GATE", &server.path);
    command.args(args(
        &prompt,
        &turn.candidate.model,
        turn.resume,
        guarded,
        turn.candidate.api(),
    ));
    apply_keys(&mut command, turn.candidate)?;
    run_json_lines(command, turn, |ev| {
        for out in parse(ev) {
            turn.sink.emit(out);
        }
    })
}

/// Un evento de `stream-json`. La respuesta llega entera en el evento final.
pub fn parse(ev: &Value) -> Vec<Out> {
    let kind = ev["event"].as_str().unwrap_or("");
    let body = &ev[kind];
    let mut out: Vec<Out> = body["conversation_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|id| Out::Session(id.into()))
        .into_iter()
        .collect();
    match kind {
        "step_update" if body["step_type"] == "tool" && body["state"] == "ACTIVE" => {
            let mut input = body["tool_info"]["parameters"].clone();
            let mut name = body["tool_name"].as_str().unwrap_or("").to_string();
            if let Some(command) = input.get("CommandLine").cloned() {
                input = json!({"command": command});
                name = "Bash".into();
            }
            out.push(Out::Tool { name, input });
        }
        // Si falla, solo el error (sin texto delante): si no, no se cambiaría de modelo.
        "result" if body["status"] != "SUCCESS" => {
            let why = [
                &body["error"]["message"],
                &body["error"],
                &body["response"],
                &body["status"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|t| !t.trim().is_empty())
            .unwrap_or("error");
            out.push(Out::Error(why.into()));
        }
        "result" => {
            if let Some(t) = body["response"].as_str().filter(|t| !t.trim().is_empty()) {
                out.push(Out::Text(t.into()));
            } else if body["denied_actions"]
                .as_array()
                .is_some_and(|d| !d.is_empty())
            {
                out.push(Out::Text(crate::agent::DENIED_REPLY.into()));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sin_filtro_va_en_modo_plan_y_siempre_con_bloqueos() {
        let plan = args("hola", "", None, false, false);
        assert!(plan.windows(2).any(|w| w == ["--mode", "plan"]));
        let free = args("hola", "m", Some("c1"), true, true);
        assert!(
            !free.contains(&"plan".to_string()) && !free.iter().any(|a| a.contains("dangerously"))
        );
        let settings: Value =
            serde_json::from_str(&free[free.iter().position(|a| a == "--settings").unwrap() + 1])
                .unwrap();
        assert_eq!(settings["modelProvider"], "gemini");
        assert!(
            settings["permissions"]["deny"]
                .as_array()
                .unwrap()
                .contains(&json!("command(rm -rf /)"))
        );
    }

    #[test]
    fn el_hook_falla_cerrado() {
        let root = std::env::temp_dir().join(format!("jz-agy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, ws) = (root.join("home"), root.join("ws"));
        std::fs::create_dir_all(&ws).unwrap();
        assert!(guard(&home, &ws, "x").is_err(), "sin carpeta de confianza");
        let settings = home.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, json!({"trustedWorkspaces": [ws]}).to_string()).unwrap();
        assert_eq!(guard(&home, &ws, "jarvis-zero hook"), Ok(()));
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(ws.join(".agents/hooks.json")).unwrap())
                .unwrap();
        assert_eq!(
            written["jarvis-zero"]["PreToolUse"][0]["hooks"][0]["command"],
            "jarvis-zero hook"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn el_limite_llega_como_error_sin_texto_delante() {
        let ev = json!({"event": "result", "result": {"conversation_id": "c1", "status": "ERROR", "response": "parcial",
            "error": "Individual quota reached. Please upgrade your subscription to increase your limits."}});
        assert_eq!(parse(&ev), [Out::Session("c1".into()), Out::Error("Individual quota reached. Please upgrade your subscription to increase your limits.".into())]);
    }
}
