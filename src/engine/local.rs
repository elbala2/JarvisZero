//! El modelo local ([`crate::local`]) como un programa más de la lista. Es pequeño y no usa
//! herramientas: contesta directamente. Como el servidor no guarda conversaciones, se guardan aquí
//! (`~/.local/state/jarvis-zero/local-sessions/`) para poder retomarlas.

use super::{Out, Turn};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Mensajes que se guardan como mucho (además del de sistema).
const HISTORY_MAX: usize = 40;

pub const NOTE: &str = "Eres el modelo local de respaldo de Jarvis, pequeño y sin herramientas: no puedes ejecutar \
órdenes, ver archivos ni usar conectores. Responde directamente, breve y en el idioma del usuario. Si te piden \
hacer algo en el ordenador o en el móvil, di que ahora mismo no puedes hacerlo.";

fn dir() -> PathBuf {
    crate::config::state_dir().join("local-sessions")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() < 80 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn load(id: &str) -> Vec<Value> {
    if !valid_id(id) {
        return Vec::new();
    }
    std::fs::read_to_string(dir().join(format!("{id}.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        .unwrap_or_default()
}

fn save(id: &str, messages: &[Value]) {
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(
        dir().join(format!("{id}.json")),
        Value::from(messages.to_vec()).to_string(),
    );
}

/// Recorta lo más antiguo, conservando el mensaje de sistema.
pub fn trim(messages: &mut Vec<Value>) {
    let start = usize::from(messages.first().is_some_and(|m| m["role"] == "system"));
    let excess = messages.len().saturating_sub(start + HISTORY_MAX);
    messages.drain(start..start + excess);
}

pub fn run(turn: &Turn) -> std::io::Result<()> {
    let mut messages = turn.resume.map(load).unwrap_or_default();
    if messages.is_empty() {
        let system = [turn.system.trim(), NOTE]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": turn.prompt}));
    match crate::local::chat(turn.local, &turn.candidate.model, &messages) {
        Ok(text) => {
            messages.push(json!({"role": "assistant", "content": text}));
            trim(&mut messages);
            let id = match turn.resume.filter(|id| valid_id(id)) {
                Some(id) => id.to_string(),
                None => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    format!("local-{}-{}", now.as_millis(), std::process::id())
                }
            };
            save(&id, &messages);
            turn.sink.emit(Out::Session(id));
            turn.sink.emit(Out::Text(text));
        }
        Err(e) => turn.sink.emit(Out::Error(format!("modelo local: {e}"))),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorta_sin_perder_el_sistema() {
        let mut m: Vec<Value> = vec![json!({"role": "system", "content": "s"})];
        m.extend((0..50).map(|i| json!({"role": "user", "content": i})));
        trim(&mut m);
        assert_eq!(m.len(), HISTORY_MAX + 1);
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[1]["content"], 10);
        assert!(!valid_id("../x") && valid_id("local-1-2"));
    }
}
