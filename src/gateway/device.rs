//! Herramientas del móvil (CONTRACT.md de JarvisMobile, §7), en forma de MCP. Los nombres son estables:
//! la app los ejecuta al recibir `tool_call`. El móvil puede mandar su propia lista en `hello.tools`.

use serde_json::{Value, json};

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name": name, "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required}})
}

pub fn default_tools() -> Vec<Value> {
    let iso = |d: &str| json!({"type": "string", "description": format!("{d} (ISO 8601 con zona horaria)")});
    let s = |d: &str| json!({"type": "string", "description": d});
    vec![
        tool(
            "calendar_list_events",
            "Lista los eventos del calendario del móvil.",
            json!({"from": iso("Desde cuándo; por defecto, ahora"), "days": {"type": "integer", "minimum": 1, "maximum": 30, "description": "Cuántos días (por defecto 7)"}}),
            &[],
        ),
        tool(
            "calendar_create_event",
            "Crea un evento en el calendario del móvil.",
            json!({"title": s("Título"), "start": iso("Inicio"), "end": iso("Fin"), "location": s("Lugar"),
                "description": s("Descripción"), "reminderMinutes": {"type": "integer", "description": "Aviso, minutos antes"}}),
            &["title", "start"],
        ),
        tool(
            "reminder_create",
            "Crea un recordatorio que suena en el móvil a esa hora.",
            json!({"text": s("Qué recordar"), "at": iso("Cuándo")}),
            &["text", "at"],
        ),
        tool(
            "alarm_set",
            "Pone una alarma en la aplicación Reloj nativa de este móvil mediante ACTION_SET_ALARM. No la envía al PC; el móvil pide confirmación antes de abrir Reloj.",
            json!({"at": iso("Hora local de la alarma"), "label": s("Texto que mostrará la alarma")}),
            &["at"],
        ),
        tool(
            "web_open",
            "Abre una web en el navegador del móvil.",
            json!({"url": s("URL https")}),
            &["url"],
        ),
        tool(
            "email_compose",
            "Abre el correo del móvil con un borrador (no lo envía).",
            json!({"to": {"type": "array", "items": {"type": "string"}}, "subject": s("Asunto"), "body": s("Texto")}),
            &[],
        ),
        tool(
            "contact_call",
            "Prepara una llamada a un contacto o número (el usuario la confirma).",
            json!({"name": s("Contacto"), "number": s("Número")}),
            &[],
        ),
        tool(
            "contact_sms",
            "Abre un SMS con el texto a un contacto o número (no lo envía).",
            json!({"name": s("Contacto"), "number": s("Número"), "text": s("Texto")}),
            &[],
        ),
        tool(
            "share_text",
            "Comparte un texto desde el móvil.",
            json!({"text": s("Texto")}),
            &["text"],
        ),
        tool(
            "current_time",
            "La fecha, hora y zona horaria del móvil.",
            json!({}),
            &[],
        ),
    ]
}

/// Valida la lista que manda el móvil (cada una con `name` sencillo); si no vale, la de siempre.
pub fn from_hello(tools: &Value) -> Vec<Value> {
    let valid = validate(tools);
    if valid.is_empty() {
        default_tools()
    } else {
        valid
    }
}

/// Las herramientas válidas de una lista (nombre sencillo; `parameters` de OpenAI como `inputSchema`).
pub fn validate(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| {
            t["name"].as_str().is_some_and(|n| {
                !n.is_empty()
                    && n.len() <= 64
                    && n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
        })
        .map(|t| {
            let mut t = t.clone();
            if !t["inputSchema"].is_object() {
                t["inputSchema"] = t
                    .get("parameters")
                    .filter(|p| p.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
            }
            t
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn las_del_contrato_y_las_que_manda_el_movil() {
        let names: Vec<String> = default_tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names.len(), 10);
        assert!(
            names.contains(&"calendar_create_event".to_string())
                && names.contains(&"current_time".to_string())
                && names.contains(&"alarm_set".to_string())
        );
        let own = from_hello(
            &json!([{"name": "torch_on", "parameters": {"type": "object"}}, {"name": "mal nombre"}]),
        );
        assert_eq!(own.len(), 1);
        assert_eq!(own[0]["inputSchema"]["type"], "object");
        assert_eq!(from_hello(&Value::Null).len(), 10);
    }

    #[test]
    fn la_alarma_de_las_nueve_se_anuncia_en_el_movil_y_no_se_inventa_si_falta() {
        let local = default_tools()
            .into_iter()
            .find(|t| t["name"] == "alarm_set")
            .unwrap();
        assert!(
            local["description"]
                .as_str()
                .unwrap()
                .contains("No la envía al PC")
        );
        assert_eq!(local["inputSchema"]["required"], json!(["at"]));

        // Una lista explícita sin alarm_set significa que esa capacidad no está disponible:
        // conservarla permite devolver fallo, en vez de sustituirla por un trabajo en el PC.
        let unavailable = from_hello(&json!([
            {"name": "current_time", "parameters": {"type": "object"}}
        ]));
        assert!(unavailable.iter().all(|t| t["name"] != "alarm_set"));
    }
}
