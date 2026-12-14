//! Cómo se enseñan los conectores a una persona: el progreso («Buscando en Gmail…»), el permiso con
//! sus datos sueltos en vez del JSON y un resumen de lo que devuelven. Lo usan los clientes de
//! escritorio (Jarvis); el móvil tiene su propia versión (`ConnectorCards.kt`) con las mismas reglas.

use serde_json::Value;

/// Herramientas con ese prefijo que no son de un conector (el móvil y los equipos del usuario).
const NOT_CONNECTORS: [&str; 2] = ["movil", "pc"];

/// «mcp__conectores__gmail__search_threads», «conectores_gmail__search_threads» o
/// «gmail__search_threads» → («gmail», «search_threads»). `None` si no es de un conector.
pub fn parse_tool(raw: &str) -> Option<(String, String)> {
    let short = raw
        .strip_prefix("mcp__")
        .unwrap_or(raw)
        .trim_start_matches("conectores__")
        .trim_start_matches("conectores_");
    let (connector, tool) = short.split_once("__")?;
    if connector.is_empty() || tool.is_empty() || NOT_CONNECTORS.contains(&connector) {
        return None;
    }
    Some((connector.to_string(), tool.to_string()))
}

const VERBS: [(&str, &str); 26] = [
    ("search", "Buscar"), ("find", "Buscar"), ("query", "Consultar"), ("list", "Ver"), ("get", "Ver"),
    ("read", "Leer"), ("fetch", "Ver"), ("create", "Crear"), ("add", "Añadir"), ("insert", "Añadir"),
    ("send", "Enviar"), ("reply", "Responder"), ("forward", "Reenviar"), ("update", "Cambiar"),
    ("edit", "Cambiar"), ("modify", "Cambiar"), ("move", "Mover"), ("delete", "Borrar"),
    ("remove", "Quitar"), ("trash", "Tirar a la papelera"), ("archive", "Archivar"), ("label", "Etiquetar"),
    ("respond", "Responder"), ("suggest", "Proponer"), ("download", "Descargar"), ("upload", "Subir"),
];
const NOUNS: [(&str, &str); 30] = [
    ("message", "mensaje"), ("messages", "mensajes"), ("email", "correo"), ("emails", "correos"),
    ("mail", "correo"), ("thread", "conversación"), ("threads", "conversaciones"), ("draft", "borrador"),
    ("drafts", "borradores"), ("event", "evento"), ("events", "eventos"), ("calendar", "calendario"),
    ("page", "página"), ("pages", "páginas"), ("issue", "incidencia"), ("issues", "incidencias"),
    ("task", "tarea"), ("tasks", "tareas"), ("file", "archivo"), ("files", "archivos"),
    ("comment", "comentario"), ("comments", "comentarios"), ("label", "etiqueta"), ("labels", "etiquetas"),
    ("attachment", "adjunto"), ("database", "base de datos"), ("project", "proyecto"),
    ("projects", "proyectos"), ("user", "usuario"), ("users", "usuarios"),
];

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// «search_threads» → «Buscar conversaciones»; si el servicio da un título, ese.
pub fn humanize(tool: &str, title: Option<&str>) -> String {
    if let Some(t) = title.filter(|t| !t.trim().is_empty() && *t != tool) {
        return t.to_string();
    }
    let words: Vec<String> = tool
        .split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let Some(first) = words.first() else { return tool.to_string() };
    let verb = lookup(&VERBS, first);
    let rest = words
        .iter()
        .skip(usize::from(verb.is_some()))
        .map(|w| lookup(&NOUNS, w).map(String::from).unwrap_or_else(|| w.clone()));
    capitalize(&verb.map(String::from).into_iter().chain(rest).collect::<Vec<_>>().join(" "))
}

/// El nombre que se enseña de un conector sin título conocido («google-calendar» → «Google-calendar»).
pub fn title_of(name: &str) -> String {
    capitalize(name)
}

/// Texto de progreso: «Buscando en Gmail…».
pub fn progress(title: &str, tool: &str) -> String {
    let verb = tool.split(['_', '-']).next().unwrap_or("").to_lowercase();
    match verb.as_str() {
        "search" | "find" | "query" => format!("Buscando en {title}…"),
        "list" | "get" | "read" | "fetch" => format!("Consultando {title}…"),
        "send" => format!("Enviando con {title}…"),
        "create" | "add" | "insert" => format!("Creando en {title}…"),
        "delete" | "remove" | "trash" => format!("Borrando en {title}…"),
        _ => format!("Usando {title}…"),
    }
}

const RECIPIENT_KEYS: [&str; 7] = ["to", "recipient", "recipients", "attendees", "cc", "emails", "email"];
const TITLE_KEYS: [&str; 4] = ["subject", "title", "summary", "name"];
const BODY_KEYS: [&str; 9] = ["body", "text", "content", "message", "description", "markdown", "plain_text", "html_body", "comment"];
const WHEN_KEYS: [&str; 8] = ["start", "end", "date", "due", "due_date", "time", "startTime", "endTime"];

/// Un valor como texto: cadena, número, o `{dateTime}`/`{date}`/`{email}`/`{name}`; listas unidas por comas.
pub fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "sí" } else { "no" }.to_string()),
        Value::Object(_) => ["dateTime", "date", "email", "name", "displayName", "value"]
            .iter()
            .find_map(|k| text(&v[*k])),
        Value::Array(a) => {
            let parts: Vec<String> = a.iter().filter_map(text).collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        Value::Null => None,
    }
}

fn label(key: &str) -> String {
    match key {
        "start" | "startTime" => "Empieza".into(),
        "end" | "endTime" => "Termina".into(),
        "date" => "Fecha".into(),
        "due" | "due_date" => "Vence".into(),
        "time" => "Hora".into(),
        k => capitalize(&k.replace('_', " ")),
    }
}

/// El permiso de un conector para la ventana de confirmación: la pregunta («¿Enviar mensaje con
/// Gmail?») y el detalle en líneas legibles (Para, Asunto, texto, fechas y lo demás corto).
/// `connector`: `{name, title, tool, toolTitle, arguments, destructive}`.
pub fn permission(connector: &Value) -> (String, String) {
    let tool = connector["tool"].as_str().unwrap_or("");
    let title = connector["title"].as_str().map(String::from).unwrap_or_else(|| title_of(connector["name"].as_str().unwrap_or("")));
    let action = humanize(tool, connector["toolTitle"].as_str());
    let a = &connector["arguments"];
    let mut used: Vec<&str> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let to: Vec<String> = RECIPIENT_KEYS
        .iter()
        .filter_map(|k| text(&a[*k]).map(|t| {
            used.push(k);
            t
        }))
        .collect();
    if !to.is_empty() {
        lines.push(format!("Para: {}", to.join(", ")));
    }
    if let Some((k, t)) = TITLE_KEYS.iter().find_map(|k| text(&a[*k]).map(|t| (*k, t))) {
        used.push(k);
        lines.push(format!("{}: {t}", if k == "subject" { "Asunto".into() } else { label(k) }));
    }
    for k in WHEN_KEYS {
        if let Some(t) = text(&a[k]) {
            used.push(k);
            lines.push(format!("{}: {t}", label(k)));
        }
    }
    let body = BODY_KEYS.iter().find_map(|k| text(&a[*k]).map(|t| (*k, t)));
    if let Some((k, _)) = &body {
        used.push(k);
    }
    if let Some(o) = a.as_object() {
        for (k, v) in o.iter().filter(|(k, _)| !used.contains(&k.as_str())).take(4) {
            if let Some(t) = text(v).filter(|t| t.chars().count() <= 120) {
                lines.push(format!("{}: {t}", label(k)));
            }
        }
    }
    if let Some((_, b)) = body {
        lines.push(String::new());
        lines.push(b.chars().take(1500).collect());
    }
    let warn = if connector["destructive"] == false { "" } else { " (no se puede deshacer)" };
    (format!("¿{action} con {title}?{warn}"), lines.join("\n"))
}

const ITEM_TITLE: [&str; 8] = ["subject", "title", "name", "summary", "snippet", "text", "message", "displayName"];
const ITEM_SECOND: [&str; 10] = ["from", "sender", "start", "date", "due", "status", "state", "author", "email", "updated"];

/// Los elementos de una lista: la raíz si es una lista, o la primera lista de objetos dentro (dos niveles).
fn items(v: &Value, depth: u8) -> Vec<&Value> {
    match v {
        Value::Array(a) => a.iter().filter(|x| x.is_object()).collect(),
        Value::Object(o) if depth < 2 => o.values().map(|x| items(x, depth + 1)).find(|f| !f.is_empty()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn item_line(o: &Value) -> Option<String> {
    let title: String = ITEM_TITLE.iter().find_map(|k| text(&o[*k]))?.chars().take(120).collect();
    Some(match ITEM_SECOND.iter().find_map(|k| text(&o[*k])) {
        Some(s) => format!("{title} · {}", s.chars().take(60).collect::<String>()),
        None => title,
    })
}

/// Resumen corto de lo que ha devuelto un conector (`connector_result`), en líneas para el chat:
/// «Gmail · Buscar conversaciones «factura»» y hasta cinco elementos. `None` si no hay nada que enseñar.
pub fn result_summary(result: &Value) -> Option<String> {
    let title = result["title"].as_str().map(String::from)
        .unwrap_or_else(|| title_of(result["connector"].as_str().unwrap_or("")));
    let action = humanize(result["tool"].as_str().unwrap_or(""), result["toolTitle"].as_str());
    let query = text(&result["arguments"]["query"]).or_else(|| text(&result["arguments"]["q"]));
    let head = match query {
        Some(q) => format!("{title} · {action} «{}»", q.chars().take(60).collect::<String>()),
        None => format!("{title} · {action}"),
    };
    let raw = result["text"].as_str().unwrap_or("").trim();
    let data = match &result["data"] {
        Value::Null => serde_json::from_str::<Value>(raw).ok().filter(|v| v.is_object() || v.is_array()),
        d => Some(d.clone()),
    };
    if let Some(d) = &data {
        let list: Vec<String> = items(d, 0).into_iter().filter_map(item_line).collect();
        if !list.is_empty() {
            let mut out = vec![head];
            out.extend(list.iter().take(5).map(|l| format!("• {l}")));
            if list.len() > 5 {
                out.push(format!("y {} más", list.len() - 5));
            }
            return Some(out.join("\n"));
        }
        let one = ITEM_TITLE.iter().find_map(|k| text(&d[*k]))?;
        return Some(format!("{head}\n• {}", one.chars().take(160).collect::<String>()));
    }
    (!raw.is_empty()).then(|| format!("{head}\n{}", raw.chars().take(400).collect::<String>()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reconoce_las_herramientas_de_conector() {
        assert_eq!(parse_tool("mcp__conectores__gmail__search_threads"), Some(("gmail".into(), "search_threads".into())));
        assert_eq!(parse_tool("conectores_notion__create_page"), Some(("notion".into(), "create_page".into())));
        assert_eq!(parse_tool("gmail__send"), Some(("gmail".into(), "send".into())));
        assert_eq!(parse_tool("mcp__conectores__pc__ask"), None);
        assert_eq!(parse_tool("Bash"), None);
    }

    #[test]
    fn nombres_y_progreso_legibles() {
        assert_eq!(humanize("search_threads", None), "Buscar conversaciones");
        assert_eq!(humanize("x", Some("Create page")), "Create page");
        assert_eq!(progress("Gmail", "search_threads"), "Buscando en Gmail…");
    }

    #[test]
    fn el_permiso_se_lee_sin_json() {
        let (q, d) = permission(&json!({"name": "gmail", "title": "Gmail", "tool": "send_message",
            "arguments": {"to": ["ana@x.es"], "subject": "Cena", "body": "Llego a las 9", "start": {"dateTime": "2026-12-15T10:00"}},
            "destructive": true}));
        assert_eq!(q, "¿Enviar mensaje con Gmail? (no se puede deshacer)");
        assert_eq!(d, "Para: ana@x.es\nAsunto: Cena\nEmpieza: 2026-12-15T10:00\n\nLlego a las 9");
    }

    #[test]
    fn el_resultado_se_resume_en_lineas() {
        let r = json!({"connector": "gmail", "title": "Gmail", "tool": "search_threads", "arguments": {"query": "factura"},
            "text": "{\"threads\":[{\"subject\":\"Factura luz\",\"from\":\"Iberdrola\"}]}"});
        assert_eq!(result_summary(&r).unwrap(), "Gmail · Buscar conversaciones «factura»\n• Factura luz · Iberdrola");
        assert_eq!(result_summary(&json!({"connector": "x", "tool": "t", "text": ""})), None);
    }
}
